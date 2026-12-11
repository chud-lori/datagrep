package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/trinodb/trino-go-client/trino"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/secret"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

func TestColumnTypesMapOntoLogicalTypes(t *testing.T) {
	for native, want := range map[string]string{
		"boolean":                     wire.Bool,
		"tinyint":                     wire.I64,
		"bigint":                      wire.I64,
		"real":                        wire.F64,
		"double":                      wire.F64,
		"decimal(12,2)":               wire.Decimal,
		"decimal(38, 0)":              wire.Decimal,
		"varchar":                     wire.Str,
		"varchar(25)":                 wire.Str,
		"char(3)":                     wire.Str,
		"varbinary":                   wire.Bytes,
		"json":                        wire.JSON,
		"date":                        wire.Date,
		"time(3)":                     wire.Time,
		"time(3) with time zone":      wire.Str,
		"timestamp(6)":                wire.Timestamp,
		"timestamp with time zone":    wire.Timestamp,
		"time with time zone":         wire.Str,
		"timestamp(3) with time zone": wire.Timestamp,
		"uuid":                        wire.UUID,
		"array(integer)":              wire.Array,
		"map(varchar, bigint)":        wire.JSON,
		"row(a integer, b varchar)":   wire.JSON,
		"interval day to second":      wire.Str,
		"ipaddress":                   wire.Str,
		"HyperLogLog":                 wire.Str,
	} {
		if got := logicalFor(native); got != want {
			t.Errorf("%s: got %s, want %s", native, got, want)
		}
	}
}

func encoded(col column, v any) string {
	b, _ := json.Marshal(encodeCell(col, v))
	return string(b)
}

func TestCellsEncodeForTheirDeclaredType(t *testing.T) {
	jakarta, err := time.LoadLocation("Asia/Jakarta")
	if err != nil {
		t.Skip("no tzdata")
	}
	at := time.Date(2024, 1, 1, 12, 0, 0, 0, jakarta)
	for _, c := range []struct {
		col  column
		v    any
		want string
	}{
		{column{"bigint", wire.I64}, int64(-7), `-7`},
		{column{"double", wire.F64}, 1.5, `1.5`},
		{column{"double", wire.F64}, nan(), `"NaN"`},
		{column{"decimal(12,2)", wire.Decimal}, "3.10", `"3.10"`},
		{column{"varbinary", wire.Bytes}, []byte("hi"), `"aGk="`},
		{column{"json", wire.JSON}, `{"a":1}`, `"{\"a\":1}"`},
		{column{"date", wire.Date}, time.Date(1970, 1, 3, 0, 0, 0, 0, time.UTC), `2`},
		{column{"time(3)", wire.Time}, time.Date(0, 1, 1, 1, 0, 0, 5, time.UTC), `3600000000005`},
		{column{"timestamp(3) with time zone", wire.Timestamp}, at, `{"us":1704085200000000,"tz":"Asia/Jakarta"}`},
		{column{"timestamp(3) with time zone", wire.Timestamp}, at.In(time.FixedZone("", -5*3600)), `{"us":1704085200000000,"tz":"-05:00"}`},
		{column{"timestamp(3) with time zone", wire.Timestamp}, at.UTC(), `{"us":1704085200000000,"tz":"utc"}`},
		{column{"timestamp(3)", wire.Timestamp}, at, `{"us":1704110400000000,"tz":"naive"}`},
		{column{"array(integer)", wire.Array}, []any{int64(1), nil}, `[1,null]`},
		{column{"array(array(varchar))", wire.Array}, []any{[]any{"a"}}, `[{"$t":"array","v":["a"]}]`},
		{column{"array(map(varchar,bigint))", wire.Array}, []any{map[string]any{"k": int64(1)}}, `[{"$t":"json","v":"{\"k\":1}"}]`},
		{column{"map(varchar,double)", wire.JSON}, map[string]any{"b": 1.5, "a": nan()}, `"{\"a\":\"NaN\",\"b\":1.5}"`},
		{column{"bigint", wire.I64}, "oops", `{"$t":"str","v":"oops"}`},
	} {
		if got := encoded(c.col, c.v); got != c.want {
			t.Errorf("%s %v: got %s, want %s", c.col.native, c.v, got, c.want)
		}
	}
}

func nan() float64 {
	var zero float64
	return zero / zero
}

func TestStatementsLoseTheirTrailingSemicolons(t *testing.T) {
	for in, want := range map[string]string{
		"SELECT 1;":         "SELECT 1",
		"SELECT ';' ;\n\t;": "SELECT ';'",
		"SELECT 1":          "SELECT 1",
	} {
		if got := trimStatement(in); got != want {
			t.Errorf("%q: got %q, want %q", in, got, want)
		}
	}
}

func TestTrinoErrorsMapToKinds(t *testing.T) {
	var we *wire.Error
	failed := &trino.ErrQueryFailed{StatusCode: 200, Reason: &trino.ErrTrino{
		Message: "Table 'memory.default.nope' does not exist", ErrorName: "TABLE_NOT_FOUND",
	}}
	q := queryError(context.Background(), failed)
	if !errors.As(q, &we) || we.Kind != wire.KindQuery || *we.Code != "TABLE_NOT_FOUND" {
		t.Fatalf("got %#v", q)
	}
	c := queryError(context.Background(), trino.ErrQueryCancelled)
	if !errors.As(c, &we) || we.Kind != wire.KindCancelled {
		t.Fatalf("got %#v", c)
	}
	auth := connectError(context.Background(), &trino.ErrQueryFailed{StatusCode: 401, Reason: errors.New("Unauthorized")})
	if !errors.As(auth, &we) || we.Kind != wire.KindAuth {
		t.Fatalf("got %#v", auth)
	}
	if queryError(context.Background(), nil) != nil {
		t.Fatal("nil error became an error")
	}
}

func TestAPasswordWithoutTLSIsRefusedBeforeDialling(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	dialled := make(chan struct{}, 1)
	go func() {
		if c, err := ln.Accept(); err == nil {
			dialled <- struct{}{}
			c.Close()
		}
	}()
	port := ln.Addr().(*net.TCPAddr).Port
	_, _, err = engine{}.Connect(context.Background(), wire.ConnectParams{
		Config:  map[string]any{"host": "127.0.0.1", "port": float64(port), "user": "alice"},
		Secrets: map[string]secret.Secret{"password": secret.New("trino-secret-31")},
	})
	var we *wire.Error
	if !errors.As(err, &we) || we.Kind != wire.KindConfig {
		t.Fatalf("got %v", err)
	}
	if strings.Contains(err.Error(), "trino-secret-31") {
		t.Fatalf("password in error: %v", err)
	}
	select {
	case <-dialled:
		t.Fatal("the password was sent over plaintext")
	case <-time.After(200 * time.Millisecond):
	}
}

// Live check against a real server: DATAGREP_TRINO="host:port user".
func live(t *testing.T) rpc.Conn {
	spec := strings.Fields(os.Getenv("DATAGREP_TRINO"))
	if len(spec) != 2 {
		t.Skip("DATAGREP_TRINO not set")
	}
	host, portText, _ := net.SplitHostPort(spec[0])
	port, _ := net.LookupPort("tcp", portText)
	c, _, err := engine{}.Connect(context.Background(), wire.ConnectParams{
		Config: map[string]any{"host": host, "port": float64(port), "user": spec[1], "catalog": "memory", "schema": "default"},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Close() })
	return c
}

func drain(t *testing.T, cur rpc.Cursor) [][]any {
	t.Helper()
	var all [][]any
	for {
		rows, done, err := cur.Fetch(context.Background(), wire.FetchParams{MaxRows: 300, MaxBytes: 1 << 20})
		if err != nil {
			t.Fatal(err)
		}
		all = append(all, rows...)
		if done {
			cur.Close()
			return all
		}
	}
}

func exec(t *testing.T, c rpc.Conn, stmt string, args ...any) [][]any {
	t.Helper()
	cur, _, err := c.Execute(context.Background(), wire.ExecuteParams{Text: stmt}, args)
	if err != nil {
		t.Fatalf("%s: %v", stmt, err)
	}
	if cur == nil {
		return nil
	}
	return drain(t, cur)
}

func TestLiveStreamsAndTypes(t *testing.T) {
	c := live(t)
	if n := len(exec(t, c, "SELECT * FROM tpch.tiny.orders")); n != 15000 {
		t.Fatalf("got %d rows", n)
	}
	cur, shape, err := c.Execute(context.Background(), wire.ExecuteParams{Text: `SELECT
		DECIMAL '3.10' AS d,
		TIMESTAMP '2024-01-01 12:00:00.123 Asia/Jakarta' AS tz,
		TIMESTAMP '2024-01-01 12:00:00' AS naive,
		ARRAY[1, NULL] AS a,
		MAP(ARRAY['k'], ARRAY[1]) AS m,
		CAST(ROW(1, 'x') AS ROW(n integer, s varchar)) AS r,
		JSON '{"a":[1,2]}' AS j,
		X'6869' AS b,
		DATE '1970-01-03' AS day,
		UUID '6ba7b810-9dad-11d1-80b4-00c04fd430c8' AS u,
		CAST(NULL AS varchar) AS n,
		? AS p;`}, []any{"bound"})
	if err != nil {
		t.Fatal(err)
	}
	got, _ := json.Marshal(drain(t, cur))
	want := `[["3.10",{"us":1704085200123000,"tz":"Asia/Jakarta"},{"us":1704110400000000,"tz":"naive"},[1,null],` +
		`"{\"k\":1}","{\"n\":1,\"s\":\"x\"}","{\"a\":[1,2]}","aGk=",2,"6ba7b810-9dad-11d1-80b4-00c04fd430c8",null,"bound"]]`
	if string(got) != want {
		t.Fatalf("got  %s\nwant %s\n(shape %+v)", got, want, shape.Fields)
	}
}

func TestLiveReadOnlyIsEnforcedByTheServer(t *testing.T) {
	c := live(t)
	ctx := context.Background()
	table := fmt.Sprintf("dg_ro_%d", time.Now().UnixNano())
	exec(t, c, "CREATE TABLE "+table+" (x bigint)")
	t.Cleanup(func() {
		c.SetReadOnly(ctx, false)
		c.Execute(ctx, wire.ExecuteParams{Text: "DROP TABLE IF EXISTS " + table}, nil)
	})
	if e, _ := c.SetReadOnly(ctx, true); e != wire.EnforcementServer {
		t.Fatalf("enforcement %q", e)
	}
	for _, stmt := range []string{
		"INSERT INTO " + table + " VALUES (1)",
		"CREATE TABLE " + table + "_copy AS SELECT * FROM " + table,
		"DROP TABLE " + table,
		"EXPLAIN ANALYZE INSERT INTO " + table + " VALUES (1)",
		"DELETE FROM " + table,
		"CALL system.runtime.kill_query(query_id => '20260101_000000_00000_aaaaa', message => 'x')",
		"START TRANSACTION READ WRITE",
	} {
		_, _, err := c.Execute(ctx, wire.ExecuteParams{Text: stmt}, nil)
		var we *wire.Error
		if !errors.As(err, &we) || we.Kind != wire.KindQuery {
			t.Fatalf("%s: got %v", stmt, err)
		}
	}
	if rows := exec(t, c, "SELECT count(*) FROM "+table); rows[0][0] != int64(0) {
		t.Fatalf("a write got through: %v", rows)
	}
	exec(t, c, "SELECT * FROM tpch.tiny.nation n JOIN "+table+" t ON n.nationkey = t.x")
	c.SetReadOnly(ctx, false)
	exec(t, c, "INSERT INTO "+table+" VALUES (1)")
}

func TestLiveSessionStateCarriesAcrossStatements(t *testing.T) {
	c := live(t)
	exec(t, c, "USE tpch.tiny")
	if rows := exec(t, c, "SELECT count(*) FROM nation"); rows[0][0] != int64(25) {
		t.Fatalf("got %v", rows)
	}
}

func TestLiveCancelStopsTheServerQueryAndTheConnectionRecovers(t *testing.T) {
	c := live(t)
	ctx, cancel := context.WithCancel(context.Background())
	tag := fmt.Sprintf("dg_cancel_%d", time.Now().UnixNano())
	time.AfterFunc(500*time.Millisecond, cancel)
	start := time.Now()
	// The server sends no columns before the first rows, so the cancel lands while execute waits.
	cur, _, err := c.Execute(ctx, wire.ExecuteParams{Text: "SELECT count(*) AS " + tag + " FROM tpch.sf100.lineitem a CROSS JOIN tpch.sf100.lineitem b"}, nil)
	if err == nil {
		_, _, err = cur.Fetch(ctx, wire.FetchParams{MaxRows: 100, MaxBytes: 1 << 20})
		cur.Close()
	}
	var we *wire.Error
	if !errors.As(err, &we) || we.Kind != wire.KindCancelled {
		t.Fatalf("got %v", err)
	}
	if waited := time.Since(start); waited > 5*time.Second {
		t.Fatalf("cancel took %v", waited)
	}
	deadline := time.Now().Add(10 * time.Second)
	for {
		rows := exec(t, c, "SELECT state FROM system.runtime.queries WHERE starts_with(query, 'SELECT count(*) AS "+tag+"')")
		if len(rows) == 1 && rows[0][0] == "FAILED" {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("server query is %v after cancel", rows)
		}
		time.Sleep(100 * time.Millisecond)
	}
	if err := c.Ping(context.Background()); err != nil {
		t.Fatalf("connection unusable after cancel: %v", err)
	}
}

func TestLiveCatalog(t *testing.T) {
	c := live(t)
	ctx := context.Background()
	prefix := "tpch"
	cats, err := c.Children(ctx, wire.ChildrenParams{Prefix: &prefix, Limit: 10})
	if err != nil || len(cats) != 1 || cats[0].Path[0] != "tpch" || cats[0].Kind != wire.KindDatabase {
		t.Fatalf("catalogs: %+v %v", cats, err)
	}
	prefix = "tiny"
	schemas, err := c.Children(ctx, wire.ChildrenParams{Path: []string{"tpch"}, Prefix: &prefix, Limit: 10})
	if err != nil || len(schemas) != 1 || schemas[0].Kind != wire.KindSchema {
		t.Fatalf("schemas: %+v %v", schemas, err)
	}
	prefix = "nat"
	tables, err := c.Children(ctx, wire.ChildrenParams{Path: []string{"tpch", "tiny"}, Prefix: &prefix, Limit: 10})
	if err != nil || len(tables) != 1 || tables[0].Path[2] != "nation" || tables[0].Kind != wire.KindTable {
		t.Fatalf("tables: %+v %v", tables, err)
	}
	cols, err := c.Children(ctx, wire.ChildrenParams{Path: []string{"tpch", "tiny", "nation"}, Limit: 2})
	if err != nil || len(cols) != 2 || cols[0].Path[3] != "nationkey" {
		t.Fatalf("columns: %+v %v", cols, err)
	}
	d, err := c.Describe(ctx, []string{"tpch", "tiny", "nation"})
	if err != nil || len(d.Fields) != 4 || d.Fields[0].Logical != wire.I64 {
		t.Fatalf("describe: %+v %v", d, err)
	}
	if _, err := c.Describe(ctx, []string{"tpch", "tiny", "nope"}); err == nil {
		t.Fatal("described a table that does not exist")
	}
}
