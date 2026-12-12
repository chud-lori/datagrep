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

	gocql "github.com/apache/cassandra-gocql-driver/v2"
	"gopkg.in/inf.v0"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/secret"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

func TestOnlyReadsRunWhileReadOnly(t *testing.T) {
	for in, want := range map[string]bool{
		"select * from t":                        true,
		"-- @limit 10\nSELECT * FROM t":          true,
		"/* a */ // b\nDESCRIBE KEYSPACES":       true,
		"DESC TABLE t":                           true,
		"INSERT INTO t (k) VALUES (1)":           false,
		"BEGIN BATCH DELETE FROM t; APPLY BATCH": false,
		"TRUNCATE t":                             false,
		"/* SELECT */ UPDATE t SET v = 1":        false,
		"-- only a comment":                      false,
		"/* unterminated":                        false,
	} {
		if got := readsOnly(in); got != want {
			t.Errorf("%q: got %v, want %v", in, got, want)
		}
	}
}

// A nil session panics if touched, so a refusal here proves nothing reached the server.
func TestAWriteOnAReadOnlyConnectionNeverLeavesTheSidecar(t *testing.T) {
	c := &cassConn{}
	c.readOnly.Store(true)
	for _, stmt := range []string{"INSERT INTO t (k) VALUES (1)", "DROP TABLE t", "USE other"} {
		_, _, err := c.Execute(context.Background(), wire.ExecuteParams{Text: stmt}, nil)
		var we *wire.Error
		if !errors.As(err, &we) || !strings.Contains(we.Message, "read-only") {
			t.Fatalf("%s: got %v", stmt, err)
		}
	}
	_, _, err := (&cassConn{}).Execute(context.Background(), wire.ExecuteParams{Text: "DELETE FROM t WHERE k = 1", ReadOnlyAssert: true}, nil)
	if err == nil || !strings.Contains(err.Error(), "read-only") {
		t.Fatalf("read_only_assert ignored: %v", err)
	}
}

func TestTypeNamesMapOntoLogicalTypes(t *testing.T) {
	for native, want := range map[string]string{
		"text":                        wire.Str,
		"varchar":                     wire.Str,
		"inet":                        wire.Str,
		"int":                         wire.I64,
		"counter":                     wire.I64,
		"varint":                      wire.Decimal,
		"decimal":                     wire.Decimal,
		"double":                      wire.F64,
		"boolean":                     wire.Bool,
		"blob":                        wire.Bytes,
		"uuid":                        wire.UUID,
		"timeuuid":                    wire.UUID,
		"timestamp":                   wire.Timestamp,
		"date":                        wire.Date,
		"time":                        wire.Time,
		"duration":                    wire.Interval,
		"list<int>":                   wire.Array,
		"frozen<set<text>>":           wire.Array,
		"tuple<int, text>":            wire.Array,
		"map<text, int>":              wire.Document,
		"frozen<map<int, list<int>>>": wire.Document,
		"address":                     wire.Document,
		"frozen<address>":             wire.Document,
		"vector<float, 3>":            wire.Vector,
		"vector<text, 2>":             wire.Array,
		"'org.example.Custom'":        wire.Str,
	} {
		if got := logicalFor(native); got != want {
			t.Errorf("%s: got %s, want %s", native, got, want)
		}
	}
}

func encoded(t *testing.T, native string, v any) string {
	t.Helper()
	info := gocql.NewNativeType(4, gocql.TypeCustom, native)
	data, err := gocql.Marshal(info, v)
	if err != nil {
		t.Fatalf("%s: %v", native, err)
	}
	got, err := encodeColumn(column{info: info, logical: logicalFor(typeName(info)), width: 1}, []any{&cell{info: info, data: data}})
	if err != nil {
		t.Fatalf("%s: %v", native, err)
	}
	b, _ := json.Marshal(got)
	return string(b)
}

func TestCellsEncodeForTheirDeclaredType(t *testing.T) {
	id := "550e8400-e29b-41d4-a716-446655440000"
	uuid, _ := gocql.ParseUUID(id)
	day := time.Date(2026, 12, 11, 0, 0, 0, 0, time.UTC)
	big30, _ := new(big.Int).SetString("123456789012345678901234567890", 10)
	dec, _ := new(inf.Dec).SetString("-12.3400")
	for _, c := range []struct {
		native string
		v      any
		want   string
	}{
		{"text", "héllo", `"héllo"`},
		{"bigint", int64(-9007199254740993), `-9007199254740993`},
		{"varint", big30, `"123456789012345678901234567890"`},
		{"decimal", dec, `"-12.3400"`},
		{"double", 1.5, `1.5`},
		{"blob", []byte{0, 1, 255}, `"AAH/"`},
		{"uuid", uuid, `"` + id + `"`},
		{"timeuuid", uuid, `"` + id + `"`},
		{"timestamp", day.Add(1500 * time.Millisecond), `{"us":1796947201500000,"tz":"utc"}`},
		{"date", day, `20798`},
		{"time", 90 * time.Second, `90000000000`},
		{"duration", gocql.Duration{Months: 1, Days: 2, Nanoseconds: 3}, `[1,2,3]`},
		{"inet", net.ParseIP("10.0.0.1"), `"10.0.0.1"`},
		{"list<int>", []int{3, 1}, `[3,1]`},
		{"set<uuid>", []gocql.UUID{uuid}, `[{"$t":"uuid","v":"` + id + `"}]`},
		{"map<int, text>", map[int]string{10: "b", 2: "a"}, `[["2","a"],["10","b"]]`},
		{"map<text, frozen<list<blob>>>", map[string][][]byte{"k": {{1}}}, `[["k",{"$t":"array","v":[{"$t":"bytes","v":"AQ=="}]}]]`},
		{"vector<float, 2>", []float32{0.5, -1}, `[0.5,-1]`},
	} {
		if got := encoded(t, c.native, c.v); got != c.want {
			t.Errorf("%s: got %s, want %s", c.native, got, c.want)
		}
	}
}

func TestANullStaysNull(t *testing.T) {
	info := gocql.NewNativeType(4, gocql.TypeInt, "")
	got, err := encodeColumn(column{info: info, logical: wire.I64, width: 1}, []any{&cell{info: info}})
	if err != nil || got != nil {
		t.Fatalf("got %v, %v", got, err)
	}
}

func TestResumeTokenRoundTrips(t *testing.T) {
	c := &cursor{pageRows: 250, start: []byte("state-a"), next: []byte("state-b"), read: 7, rows: 250}
	rows, skip, state, err := decodeResume(c.Resume())
	if err != nil || rows != 250 || skip != 7 || string(state) != "state-a" {
		t.Fatalf("mid-page: %d %d %q %v", rows, skip, state, err)
	}
	c.read = 250
	if _, skip, state, _ := decodeResume(c.Resume()); skip != 0 || string(state) != "state-b" {
		t.Fatalf("at a page end the token is the next page: %d %q", skip, state)
	}
	for _, bad := range [][]byte{nil, {1, 2, 3}, make([]byte, 8)} {
		if _, _, _, err := decodeResume(bad); err == nil {
			t.Fatalf("%v was accepted", bad)
		}
	}
}

func TestAnUnreachableServerFailsWithoutShowingThePassword(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	port := ln.Addr().(*net.TCPAddr).Port
	ln.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	_, _, err = engine{}.Connect(ctx, wire.ConnectParams{
		Config:  map[string]any{"host": "127.0.0.1", "port": float64(port), "user": "u"},
		Secrets: map[string]secret.Secret{"password": secret.New("unreachable-secret-77")},
	})
	var we *wire.Error
	if !errors.As(err, &we) || we.Kind != wire.KindConnect {
		t.Fatalf("got %v", err)
	}
	if strings.Contains(err.Error(), "unreachable-secret-77") {
		t.Fatalf("password in error: %v", err)
	}
}

// Live checks against a real server: DATAGREP_CASSANDRA="host:port user password".
func liveSpec(t *testing.T) []string {
	spec := strings.Fields(os.Getenv("DATAGREP_CASSANDRA"))
	if len(spec) != 3 {
		t.Skip("DATAGREP_CASSANDRA not set")
	}
	return spec
}

func connectAs(t *testing.T, spec []string, user, password, keyspace string) (rpc.Conn, error) {
	t.Helper()
	host, portText, _ := net.SplitHostPort(spec[0])
	port, _ := net.LookupPort("tcp", portText)
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	c, _, err := engine{}.Connect(ctx, wire.ConnectParams{
		Config:  map[string]any{"host": host, "port": float64(port), "user": user, "database": keyspace},
		Secrets: map[string]secret.Secret{"password": secret.New(password)},
	})
	return c, err
}

func live(t *testing.T, keyspace string) rpc.Conn {
	t.Helper()
	spec := liveSpec(t)
	c, err := connectAs(t, spec, spec[1], spec[2], keyspace)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Close() })
	return c
}

func run(t *testing.T, c rpc.Conn, cql string) [][]any {
	t.Helper()
	cur, _, err := c.Execute(context.Background(), wire.ExecuteParams{Text: cql}, nil)
	if err != nil {
		t.Fatalf("%s: %v", cql, err)
	}
	if cur == nil {
		return nil
	}
	return drain(t, cur, 1000)
}

func drain(t *testing.T, cur rpc.Cursor, batch uint32) [][]any {
	t.Helper()
	defer cur.Close()
	var out [][]any
	for {
		rows, done, err := cur.Fetch(context.Background(), wire.FetchParams{MaxRows: batch, MaxBytes: 1 << 22})
		if err != nil {
			t.Fatal(err)
		}
		out = append(out, rows...)
		if done {
			return out
		}
	}
}

// keyspace makes a throwaway keyspace for one test.
func keyspace(t *testing.T, c rpc.Conn, name string) string {
	t.Helper()
	ks := fmt.Sprintf("dg_%s_%d", name, os.Getpid())
	run(t, c, "CREATE KEYSPACE IF NOT EXISTS "+ks+" WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}")
	t.Cleanup(func() { run(t, c, "DROP KEYSPACE IF EXISTS "+ks) })
	return ks
}

func TestLiveTypesRoundTrip(t *testing.T) {
	admin := live(t, "")
	ks := keyspace(t, admin, "types")
	run(t, admin, "CREATE TYPE "+ks+".address (street text, zip int)")
	run(t, admin, "CREATE TABLE "+ks+`.t (
		k int PRIMARY KEY, u uuid, tu timeuuid, vi varint, de decimal, du duration, b blob,
		l list<int>, s set<text>, m map<text, int>, a frozen<address>, tp tuple<int, text>,
		ts timestamp, d date, tm time, v vector<float, 2>, n text)`)
	run(t, admin, "INSERT INTO "+ks+`.t (k, u, tu, vi, de, du, b, l, s, m, a, tp, ts, d, tm, v)
		VALUES (1, 550e8400-e29b-41d4-a716-446655440000, 50554d6e-29bb-11e5-b345-feff819cdc9f,
		123456789012345678901234567890, 12.340, 1mo2d3ns, 0x00ff, [3, 1], {'b', 'a'}, {'x': 1},
		{street: 'Main', zip: null}, (7, 'seven'), '2026-12-11T00:00:01.5Z', '2026-12-11', '00:01:30', [0.5, -1])`)
	cur, shape, err := admin.Execute(context.Background(), wire.ExecuteParams{Text: "SELECT * FROM " + ks + ".t"}, nil)
	if err != nil {
		t.Fatal(err)
	}
	rows := drain(t, cur, 10)
	if len(rows) != 1 {
		t.Fatalf("rows %v", rows)
	}
	got := map[string]string{}
	for i, f := range shape.Fields {
		b, _ := json.Marshal(rows[0][i])
		got[f.Name] = f.Logical + " " + string(b)
	}
	for col, want := range map[string]string{
		"k":  `I64 1`,
		"u":  `Uuid "550e8400-e29b-41d4-a716-446655440000"`,
		"tu": `Uuid "50554d6e-29bb-11e5-b345-feff819cdc9f"`,
		"vi": `Decimal "123456789012345678901234567890"`,
		"de": `Decimal "12.340"`,
		"du": `Interval [1,2,3]`,
		"b":  `Bytes "AP8="`,
		"l":  `Array [3,1]`,
		"s":  `Array ["a","b"]`,
		"m":  `Document [["x",1]]`,
		"a":  `Document [["street","Main"],["zip",null]]`,
		"tp": `Array [7,"seven"]`,
		"ts": `Timestamp {"us":1796947201500000,"tz":"utc"}`,
		"d":  `Date 20798`,
		"tm": `Time 90000000000`,
		"v":  `Vector [0.5,-1]`,
		"n":  `Str null`,
	} {
		if got[col] != want {
			t.Errorf("%s: got %s, want %s", col, got[col], want)
		}
	}
}

// Pages are fetched one at a time, a token taken mid-page resumes at the next unread row, and nothing is lost or repeated.
func TestLiveResumeTokenPicksUpWhereTheCursorStopped(t *testing.T) {
	admin := live(t, "")
	ks := keyspace(t, admin, "paging")
	run(t, admin, "CREATE TABLE "+ks+".t (p int, c int, PRIMARY KEY (p, c))")
	for i := range 450 {
		run(t, admin, fmt.Sprintf("INSERT INTO %s.t (p, c) VALUES (%d, %d)", ks, i%3, i))
	}
	query := "SELECT p, c FROM " + ks + ".t"
	all := run(t, admin, query)
	if len(all) != 450 {
		t.Fatalf("%d rows", len(all))
	}
	cur, _, err := admin.Execute(context.Background(), wire.ExecuteParams{Text: query, FetchRows: 100}, nil)
	if err != nil {
		t.Fatal(err)
	}
	var first [][]any
	for len(first) < 130 {
		rows, done, err := cur.Fetch(context.Background(), wire.FetchParams{MaxRows: 30, MaxBytes: 1 << 22})
		if err != nil || done {
			t.Fatalf("%v %v", err, done)
		}
		first = append(first, rows...)
	}
	token := cur.(rpc.Resumable).Resume()
	cur.Close()

	again, _, err := admin.Execute(context.Background(), wire.ExecuteParams{Text: query, Resume: token}, nil)
	if err != nil {
		t.Fatal(err)
	}
	rest := drain(t, again, 77)
	joined, _ := json.Marshal(append(first, rest...))
	want, _ := json.Marshal(all)
	if string(joined) != string(want) {
		t.Fatalf("resumed %d+%d rows do not match the %d-row result", len(first), len(rest), len(all))
	}
}

func TestLiveAWrongPasswordIsAnAuthError(t *testing.T) {
	spec := liveSpec(t)
	_, err := connectAs(t, spec, spec[1], "not-the-password-31", "")
	var we *wire.Error
	if !errors.As(err, &we) || we.Kind != wire.KindAuth {
		t.Fatalf("got %v", err)
	}
	if strings.Contains(err.Error(), "not-the-password-31") {
		t.Fatalf("password in error: %v", err)
	}
}

// A role with SELECT only is reported as server-enforced; the superuser is not.
func TestLiveReadOnlyEnforcementFollowsTheRole(t *testing.T) {
	spec := liveSpec(t)
	admin := live(t, "")
	ks := keyspace(t, admin, "ro")
	run(t, admin, "CREATE TABLE "+ks+".t (k int PRIMARY KEY)")
	role, password := fmt.Sprintf("dg_reader_%d", os.Getpid()), "reader-secret-19"
	run(t, admin, "CREATE ROLE IF NOT EXISTS "+role+" WITH PASSWORD = '"+password+"' AND LOGIN = true")
	t.Cleanup(func() { run(t, admin, "DROP ROLE IF EXISTS "+role) })
	run(t, admin, "GRANT SELECT ON KEYSPACE "+ks+" TO "+role)

	if e, err := admin.SetReadOnly(context.Background(), true); err != nil || e != wire.EnforcementClient {
		t.Fatalf("superuser: %s %v", e, err)
	}
	if _, err := admin.SetReadOnly(context.Background(), false); err != nil {
		t.Fatal(err)
	}
	var reader rpc.Conn
	var err error
	// A new role can take a moment to be visible to the authenticator.
	for range 20 {
		if reader, err = connectAs(t, spec, role, password, ks); err == nil {
			break
		}
		time.Sleep(500 * time.Millisecond)
	}
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Close()
	if e, err := reader.SetReadOnly(context.Background(), true); err != nil || e != wire.EnforcementServer {
		t.Fatalf("reader: %s %v", e, err)
	}
	// The server itself refuses the write once the sidecar's own check is off.
	if _, err := reader.SetReadOnly(context.Background(), false); err != nil {
		t.Fatal(err)
	}
	_, _, err = reader.Execute(context.Background(), wire.ExecuteParams{Text: "INSERT INTO t (k) VALUES (1)"}, nil)
	var we *wire.Error
	if !errors.As(err, &we) || we.Code == nil || *we.Code != "0x2100" {
		t.Fatalf("the server let a SELECT-only role write: %v", err)
	}
}

func TestLiveCatalog(t *testing.T) {
	admin := live(t, "")
	ks := keyspace(t, admin, "catalog")
	run(t, admin, "CREATE TABLE "+ks+".events (day date, at timeuuid, body text, PRIMARY KEY (day, at))")
	nodes, err := admin.Children(context.Background(), wire.ChildrenParams{Prefix: &ks, Limit: 10})
	if err != nil || len(nodes) != 1 || nodes[0].Kind != wire.KindDatabase {
		t.Fatalf("keyspaces: %v %v", nodes, err)
	}
	nodes, err = admin.Children(context.Background(), wire.ChildrenParams{Path: []string{ks}, Limit: 10})
	if err != nil || len(nodes) != 1 || nodes[0].Path[1] != "events" {
		t.Fatalf("tables: %v %v", nodes, err)
	}
	nodes, err = admin.Children(context.Background(), wire.ChildrenParams{Path: []string{ks, "events"}, Limit: 10})
	var names []string
	for _, n := range nodes {
		names = append(names, n.Path[2])
	}
	if err != nil || strings.Join(names, ",") != "day,at,body" {
		t.Fatalf("columns: %v %v", names, err)
	}
	d, err := admin.Describe(context.Background(), []string{ks, "events"})
	if err != nil || len(d.Fields) != 3 || d.Fields[1].Logical != wire.UUID || d.Fields[0].Nullable {
		t.Fatalf("describe: %+v %v", d, err)
	}
	if d.Extra[0] != [2]string{"partition key", "day"} || d.Extra[1] != [2]string{"clustering columns", "at"} {
		t.Fatalf("describe extra: %v", d.Extra)
	}
}

// Cassandra has no server-side cancel, so the request is abandoned here and the connection stays usable.
func TestLiveCancelAbandonsTheRequestAndTheConnectionRecovers(t *testing.T) {
	admin := live(t, "")
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	_, _, err := admin.Execute(ctx, wire.ExecuteParams{Text: "SELECT * FROM system_schema.columns"}, nil)
	var we *wire.Error
	if !errors.As(err, &we) || we.Kind != wire.KindCancelled {
		t.Fatalf("got %v", err)
	}
	if err := admin.Ping(context.Background()); err != nil {
		t.Fatalf("connection unusable after cancel: %v", err)
	}
}
