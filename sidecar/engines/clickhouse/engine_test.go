package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math/big"
	"net"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/ClickHouse/clickhouse-go/v2"
	"github.com/google/uuid"
	"github.com/shopspring/decimal"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/secret"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

func TestStatementRouting(t *testing.T) {
	for in, want := range map[string]bool{
		"select 1":                          true,
		"  (SELECT 1)":                      true,
		"-- @limit 10\nSELECT 1":            true,
		"/* a */ # b\nWITH 1 AS x SELECT x": true,
		"SHOW TABLES":                       true,
		"DESC t":                            true,
		"EXPLAIN SELECT 1":                  true,
		"EXISTS TABLE t":                    true,
		"INSERT INTO t VALUES (1)":          false,
		"ALTER TABLE t DELETE WHERE 1":      false,
		"-- only a comment":                 false,
		"/* unterminated":                   false,
	} {
		if got := returnsRows(in); got != want {
			t.Errorf("%q: got %v, want %v", in, got, want)
		}
	}
}

func TestBlockSizeFollowsTheFetchHintAboveAGranule(t *testing.T) {
	for _, c := range []struct {
		conn      *chConn
		p         wire.ExecuteParams
		wantBlock any
	}{
		{&chConn{}, wire.ExecuteParams{FetchRows: 500}, uint32(minBlockRows)},
		{&chConn{}, wire.ExecuteParams{FetchRows: 20000}, uint32(20000)},
		{&chConn{}, wire.ExecuteParams{}, nil},
		{&chConn{lockedSettings: true}, wire.ExecuteParams{FetchRows: 20000}, nil},
	} {
		if got := c.conn.settings(c.p)["max_block_size"]; got != c.wantBlock {
			t.Errorf("%+v: max_block_size %v, want %v", c.p, got, c.wantBlock)
		}
	}
	if got := (&chConn{}).settings(wire.ExecuteParams{ReadOnlyAssert: true})["readonly"]; got != 2 {
		t.Errorf("readonly %v, want 2", got)
	}
	if got, ok := (&chConn{lockedSettings: true}).settings(wire.ExecuteParams{ReadOnlyAssert: true})["readonly"]; ok {
		t.Errorf("a readonly=1 user was sent readonly %v", got)
	}
}

func TestColumnTypesMapOntoLogicalTypes(t *testing.T) {
	for native, want := range map[string]string{
		"Bool":                                wire.Bool,
		"Int32":                               wire.I64,
		"UInt32":                              wire.I64,
		"UInt64":                              wire.U64,
		"Int128":                              wire.Decimal,
		"Float64":                             wire.F64,
		"Decimal(18, 4)":                      wire.Decimal,
		"Decimal64(2)":                        wire.Decimal,
		"String":                              wire.Str,
		"LowCardinality(Nullable(String))":    wire.Str,
		"FixedString(3)":                      wire.Str,
		"Enum8('a' = 1)":                      wire.Str,
		"UUID":                                wire.UUID,
		"Date32":                              wire.Date,
		"DateTime('Asia/Jakarta')":            wire.Timestamp,
		"Nullable(DateTime64(3))":             wire.Timestamp,
		"Array(Nullable(Int64))":              wire.Array,
		"Map(String, UInt8)":                  wire.JSON,
		"Tuple(a Int8, b String)":             wire.JSON,
		"IPv6":                                wire.Str,
		"AggregateFunction(uniq, String)":     wire.Str,
		"Nullable(Decimal(9, 2))":             wire.Decimal,
		"LowCardinality(FixedString(2))":      wire.Str,
		"SimpleAggregateFunction(sum, Int64)": wire.Str,
	} {
		if got := logicalFor(native); got != want {
			t.Errorf("%s: got %s, want %s", native, got, want)
		}
	}
	for native, want := range map[string]int32{
		"Decimal(18, 4)":          4,
		"Decimal64(2)":            2,
		"Nullable(Decimal(9, 0))": 0,
		"String":                  0,
	} {
		if got := decimalScale(native); got != want {
			t.Errorf("%s: scale %d, want %d", native, got, want)
		}
	}
	if _, nullable := unwrap("LowCardinality(Nullable(String))"); !nullable {
		t.Error("LowCardinality(Nullable(String)) should be nullable")
	}
}

func encoded(col column, v any) string {
	b, _ := json.Marshal(encodeCell(col, deref(v)))
	return string(b)
}

func TestCellsEncodeForTheirDeclaredType(t *testing.T) {
	jakarta, err := time.LoadLocation("Asia/Jakarta")
	if err != nil {
		t.Skip("no tzdata")
	}
	at := time.Date(2024, 1, 1, 12, 0, 0, 0, jakarta)
	s := "x"
	var none *string
	id := uuid.MustParse("6ba7b810-9dad-11d1-80b4-00c04fd430c8")
	for _, c := range []struct {
		col  column
		v    any
		want string
	}{
		{column{"UInt8", wire.I64, 0}, uint8(255), `255`},
		{column{"Int64", wire.I64, 0}, int64(-7), `-7`},
		{column{"UInt64", wire.U64, 0}, uint64(18446744073709551615), `18446744073709551615`},
		{column{"Int128", wire.Decimal, 0}, big.NewInt(42), `"42"`},
		{column{"Decimal(9, 2)", wire.Decimal, 2}, decimal.RequireFromString("3.1"), `"3.10"`},
		{column{"Float64", wire.F64, 0}, 1.5, `1.5`},
		{column{"Nullable(String)", wire.Str, 0}, &s, `"x"`},
		{column{"Nullable(String)", wire.Str, 0}, none, `null`},
		{column{"UUID", wire.UUID, 0}, id, `"6ba7b810-9dad-11d1-80b4-00c04fd430c8"`},
		{column{"Date", wire.Date, 0}, time.Date(1970, 1, 3, 0, 0, 0, 0, time.UTC), `2`},
		{column{"DateTime('Asia/Jakarta')", wire.Timestamp, 0}, at, `{"us":1704085200000000,"tz":"Asia/Jakarta"}`},
		{column{"DateTime", wire.Timestamp, 0}, at.UTC(), `{"us":1704085200000000,"tz":"utc"}`},
		{column{"Array(Int32)", wire.Array, 0}, []int32{1, 2}, `[1,2]`},
		{column{"Array(Array(String))", wire.Array, 0}, [][]string{{"a"}}, `[{"$t":"array","v":["a"]}]`},
		{column{"Map(String, UInt8)", wire.JSON, 0}, map[string]uint8{"k": 1}, `"{\"k\":1}"`},
		{column{"IPv4", wire.Str, 0}, net.IPv4(10, 0, 0, 1), `"10.0.0.1"`},
		{column{"Int32", wire.I64, 0}, "oops", `{"$t":"str","v":"oops"}`},
	} {
		if got := encoded(c.col, c.v); got != c.want {
			t.Errorf("%s %v: got %s, want %s", c.col.native, c.v, got, c.want)
		}
	}
}

func TestClickHouseErrorsMapToKinds(t *testing.T) {
	var we *wire.Error
	auth := connectError(&clickhouse.Exception{Code: codeAuthenticationFailed, Message: "dg: Authentication failed"})
	if !errors.As(auth, &we) || we.Kind != wire.KindAuth || *we.Code != "516" {
		t.Fatalf("got %#v", auth)
	}
	q := queryError(context.Background(), &clickhouse.Exception{Code: 60, Message: "Unknown table"})
	if !errors.As(q, &we) || we.Kind != wire.KindQuery || *we.Code != "60" {
		t.Fatalf("got %#v", q)
	}
	c := queryError(context.Background(), &clickhouse.Exception{Code: codeQueryWasCancelled, Message: "cancelled"})
	if !errors.As(c, &we) || we.Kind != wire.KindCancelled {
		t.Fatalf("got %#v", c)
	}
	if queryError(context.Background(), nil) != nil {
		t.Fatal("nil error became an error")
	}
}

func TestAnUnreachableServerFailsWithoutShowingThePassword(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	port := ln.Addr().(*net.TCPAddr).Port
	ln.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	_, _, err = engine{}.Connect(ctx, wire.ConnectParams{
		Config:  map[string]any{"host": "127.0.0.1", "port": float64(port), "user": "default"},
		Secrets: map[string]secret.Secret{"password": secret.New("click-secret-77")},
	})
	if err == nil {
		t.Fatal("connected to nothing")
	}
	if strings.Contains(err.Error(), "click-secret-77") {
		t.Fatalf("password in error: %v", err)
	}
}

// Live check against a real server: DATAGREP_CLICKHOUSE="host:port user password".
func live(t *testing.T) rpc.Conn {
	spec := strings.Fields(os.Getenv("DATAGREP_CLICKHOUSE"))
	if len(spec) != 3 {
		t.Skip("DATAGREP_CLICKHOUSE not set")
	}
	host, portText, _ := net.SplitHostPort(spec[0])
	port, _ := net.LookupPort("tcp", portText)
	c, _, err := engine{}.Connect(context.Background(), wire.ConnectParams{
		Config:  map[string]any{"host": host, "port": float64(port), "user": spec[1]},
		Secrets: map[string]secret.Secret{"password": secret.New(spec[2])},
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
			return all
		}
	}
}

func TestLiveStreamsAndTypes(t *testing.T) {
	c := live(t)
	ctx := context.Background()
	cur, _, err := c.Execute(ctx, wire.ExecuteParams{Text: "SELECT number FROM system.numbers LIMIT 1000"}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if n := len(drain(t, cur)); n != 1000 {
		t.Fatalf("got %d rows", n)
	}
	cur, shape, err := c.Execute(ctx, wire.ExecuteParams{Text: `SELECT toDecimal64(3.1, 2) AS d,
		toUUID('6ba7b810-9dad-11d1-80b4-00c04fd430c8') AS u, [1, NULL]::Array(Nullable(Int8)) AS a,
		toDate('1970-01-03') AS day, CAST(NULL, 'Nullable(String)') AS n, ? AS p`}, []any{"bound"})
	if err != nil {
		t.Fatal(err)
	}
	got, _ := json.Marshal(drain(t, cur))
	if want := `[["3.10","6ba7b810-9dad-11d1-80b4-00c04fd430c8",[1,null],2,null,"bound"]]`; string(got) != want {
		t.Fatalf("got %s, want %s (shape %+v)", got, want, shape.Fields)
	}
}

func TestLiveReadOnlyIsEnforcedByTheServer(t *testing.T) {
	c := live(t)
	ctx := context.Background()
	if _, _, err := c.Execute(ctx, wire.ExecuteParams{Text: "CREATE TABLE IF NOT EXISTS default.dg_ro (x UInt8) ENGINE = Memory"}, nil); err != nil {
		t.Fatal(err)
	}
	if e, _ := c.SetReadOnly(ctx, true); e != wire.EnforcementServer {
		t.Fatalf("enforcement %q", e)
	}
	for _, stmt := range []string{"INSERT INTO default.dg_ro VALUES (1)", "SELECT 1 SETTINGS readonly = 0"} {
		_, _, err := c.Execute(ctx, wire.ExecuteParams{Text: stmt}, nil)
		var we *wire.Error
		if !errors.As(err, &we) || we.Kind != wire.KindQuery {
			t.Fatalf("%s: got %v", stmt, err)
		}
	}
	if _, _, err := c.Execute(ctx, wire.ExecuteParams{Text: "SELECT 1 SETTINGS max_threads = 1"}, nil); err != nil {
		t.Fatalf("a read with its own limits was refused: %v", err)
	}
	c.SetReadOnly(ctx, false)
	if _, _, err := c.Execute(ctx, wire.ExecuteParams{Text: "DROP TABLE default.dg_ro"}, nil); err != nil {
		t.Fatal(err)
	}
}

func TestLiveCancelStopsTheServerQueryAndTheConnectionRecovers(t *testing.T) {
	c := live(t)
	ctx, cancel := context.WithCancel(context.Background())
	cur, _, err := c.Execute(ctx, wire.ExecuteParams{Text: "SELECT sleepEachRow(1) FROM numbers(30) SETTINGS max_block_size = 1"}, nil)
	if err != nil {
		t.Fatal(err)
	}
	time.AfterFunc(300*time.Millisecond, cancel)
	start := time.Now()
	_, _, err = cur.Fetch(ctx, wire.FetchParams{MaxRows: 100, MaxBytes: 1 << 20})
	if err == nil {
		t.Fatal("a cancelled fetch succeeded")
	}
	if waited := time.Since(start); waited > 3*time.Second {
		t.Fatalf("cancel took %v", waited)
	}
	cur.Close()
	if err := c.Ping(context.Background()); err != nil {
		t.Fatalf("connection unusable after cancel: %v", err)
	}
}

func TestLiveBlockSizeReachesTheServer(t *testing.T) {
	c := live(t)
	for fetch, want := range map[uint32]string{20000: "20000", 500: "8192"} {
		cur, _, err := c.Execute(context.Background(), wire.ExecuteParams{
			Text: "SELECT toString(getSetting('max_block_size'))", FetchRows: fetch,
		}, nil)
		if err != nil {
			t.Fatal(err)
		}
		if rows := drain(t, cur); len(rows) != 1 || rows[0][0] != want {
			t.Fatalf("fetch %d: got %v, want %s", fetch, rows, want)
		}
	}
}

// Needs a server user allowed to CREATE USER, as CI's is.
func TestLiveAReadOnlyUserCanStillQuery(t *testing.T) {
	admin := live(t)
	spec := strings.Fields(os.Getenv("DATAGREP_CLICKHOUSE"))
	user, password := fmt.Sprintf("dg_ro_%d", os.Getpid()), "ro-pass-91"
	ctx := context.Background()
	for _, stmt := range []string{
		fmt.Sprintf("CREATE USER IF NOT EXISTS %s IDENTIFIED BY '%s' SETTINGS readonly = 1", user, password),
		fmt.Sprintf("GRANT SELECT ON system.* TO %s", user),
	} {
		if _, _, err := admin.Execute(ctx, wire.ExecuteParams{Text: stmt}, nil); err != nil {
			t.Fatalf("%s: %v", stmt, err)
		}
	}
	t.Cleanup(func() {
		admin.Execute(ctx, wire.ExecuteParams{Text: "DROP USER IF EXISTS " + user}, nil)
	})
	host, portText, _ := net.SplitHostPort(spec[0])
	port, _ := net.LookupPort("tcp", portText)
	c, _, err := engine{}.Connect(ctx, wire.ConnectParams{
		Config:  map[string]any{"host": host, "port": float64(port), "user": user},
		Secrets: map[string]secret.Secret{"password": secret.New(password)},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	cur, _, err := c.Execute(ctx, wire.ExecuteParams{Text: "SELECT 1", FetchRows: 500}, nil)
	if err != nil {
		t.Fatalf("a readonly=1 user could not query: %v", err)
	}
	drain(t, cur)
	c.SetReadOnly(ctx, true)
	cur, _, err = c.Execute(ctx, wire.ExecuteParams{Text: "SELECT 1", FetchRows: 500, ReadOnlyAssert: true}, nil)
	if err != nil {
		t.Fatalf("a readonly=1 user could not query with read-only on: %v", err)
	}
	drain(t, cur)
	if _, _, err := c.Execute(ctx, wire.ExecuteParams{Text: "SELECT 1 SETTINGS readonly = 0"}, nil); err == nil {
		t.Fatal("a readonly=1 user lifted its own read-only")
	}
}

func TestLiveCatalog(t *testing.T) {
	c := live(t)
	ctx := context.Background()
	prefix := "sys"
	dbs, err := c.Children(ctx, wire.ChildrenParams{Prefix: &prefix, Limit: 10})
	if err != nil || len(dbs) != 1 || dbs[0].Path[0] != "system" || dbs[0].Kind != wire.KindDatabase {
		t.Fatalf("databases: %+v %v", dbs, err)
	}
	prefix = "numbers"
	tables, err := c.Children(ctx, wire.ChildrenParams{Path: []string{"system"}, Prefix: &prefix, Limit: 1})
	if err != nil || len(tables) != 1 {
		t.Fatalf("tables: %+v %v", tables, err)
	}
	d, err := c.Describe(ctx, []string{"system", "numbers"})
	if err != nil || len(d.Fields) != 1 || d.Fields[0].Logical != wire.U64 {
		t.Fatalf("describe: %+v %v", d, err)
	}
}
