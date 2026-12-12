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

	"github.com/neo4j/neo4j-go-driver/v5/neo4j"
	"github.com/neo4j/neo4j-go-driver/v5/neo4j/dbtype"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/secret"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

func jsonOf(v any) string {
	b, err := json.Marshal(v)
	if err != nil {
		return "error: " + err.Error()
	}
	return string(b)
}

func TestValuesEncodeForTheirDeclaredTypeAndTagOtherwise(t *testing.T) {
	jakarta, err := time.LoadLocation("Asia/Jakarta")
	if err != nil {
		t.Skip("no tzdata")
	}
	at := time.Date(2024, 1, 1, 12, 0, 0, 0, jakarta)
	person := dbtype.Node{ElementId: "4:a:0", Labels: []string{"Person"}, Props: map[string]any{"name": "Ann", "age": int64(3)}}
	knows := dbtype.Relationship{ElementId: "5:a:1", Type: "KNOWS", StartElementId: "4:a:0", EndElementId: "4:a:2", Props: map[string]any{}}
	for _, c := range []struct {
		declared string
		v        any
		want     string
	}{
		{wire.I64, int64(-7), `-7`},
		{wire.F64, 1.5, `1.5`},
		{wire.F64, nan(), `"NaN"`},
		{wire.Str, "x", `"x"`},
		{wire.I64, "x", `{"$t":"str","v":"x"}`},
		{wire.Unknown, int64(1), `{"$t":"i64","v":1}`},
		{wire.Bytes, []byte("hi"), `"aGk="`},
		{wire.Date, dbtype.Date(time.Date(1970, 1, 3, 0, 0, 0, 0, time.UTC)), `2`},
		{wire.Time, dbtype.LocalTime(time.Date(0, 1, 1, 1, 0, 0, 5, time.Local)), `3600000000005`},
		{wire.Timestamp, dbtype.LocalDateTime(time.Date(2024, 1, 1, 12, 0, 0, 0, time.Local)), `{"us":1704110400000000,"tz":"naive"}`},
		{wire.Timestamp, at, `{"us":1704085200000000,"tz":"Asia/Jakarta"}`},
		{wire.Timestamp, at.In(time.FixedZone("Offset", -5*3600)), `{"us":1704085200000000,"tz":"-05:00"}`},
		{wire.Interval, dbtype.Duration{Months: 1, Days: 2, Seconds: 3, Nanos: 4}, `[1,2,3000000004]`},
		{wire.Array, []any{int64(1), nil, []any{"a"}}, `[1,null,{"$t":"array","v":["a"]}]`},
		{wire.Document, map[string]any{"b": 1.5, "a": "x"}, `[["a","x"],["b",1.5]]`},
		{wire.Document, dbtype.Point2D{X: 1, Y: 2, SpatialRefId: 7203}, `[["srid",7203],["x",1],["y",2]]`},
		{wire.Document, person, `[["elementId","4:a:0"],["labels",{"$t":"array","v":["Person"]}],["properties",{"$t":"document","v":[["age",3],["name","Ann"]]}]]`},
		{wire.Document, knows, `[["elementId","5:a:1"],["type","KNOWS"],["startElementId","4:a:0"],["endElementId","4:a:2"],["properties",{"$t":"document","v":[]}]]`},
		{wire.Str, dbtype.Time(time.Date(0, 1, 1, 1, 2, 3, 0, time.FixedZone("Offset", 3600))), `"01:02:03+01:00"`},
		{wire.Str, nil, `null`},
	} {
		if got := jsonOf(cell(c.declared, c.v)); got != c.want {
			t.Errorf("%T %v: got %s, want %s", c.v, c.v, got, c.want)
		}
	}
}

func nan() float64 {
	var zero float64
	return zero / zero
}

func TestOnlyResultsOfGraphElementsAreGraphShaped(t *testing.T) {
	n := dbtype.Node{ElementId: "1"}
	r := dbtype.Relationship{ElementId: "2"}
	p := dbtype.Path{Nodes: []dbtype.Node{n}}
	for _, c := range []struct {
		values []any
		want   bool
	}{
		{[]any{n}, true},
		{[]any{n, r, p}, true},
		{[]any{n, "x"}, false},
		{[]any{[]any{n}}, false},
		{[]any{nil}, false},
		{nil, false},
	} {
		if got := graphShaped(c.values); got != c.want {
			t.Errorf("%v: got %v", c.values, got)
		}
	}
}

func TestAGraphSendsEachElementOnceAndSpillsAcrossBatches(t *testing.T) {
	a := dbtype.Node{ElementId: "a", Labels: []string{"P"}}
	b := dbtype.Node{ElementId: "b", Labels: []string{"P"}}
	ab := dbtype.Relationship{ElementId: "ab", Type: "R", StartElementId: "a", EndElementId: "b"}
	g := &graphState{nodes: map[string]bool{}, edges: map[string]bool{}}
	for _, v := range []any{dbtype.Path{Nodes: []dbtype.Node{a, b}, Relationships: []dbtype.Relationship{ab}}, a, ab, nil} {
		if err := g.add(v); err != nil {
			t.Fatal(err)
		}
	}
	var kinds []string
	for _, row := range g.pending {
		kinds = append(kinds, row[0].(string))
	}
	if strings.Join(kinds, " ") != "node node edge" {
		t.Fatalf("got %v", kinds)
	}
	if err := g.add(int64(1)); err == nil {
		t.Fatal("a value in a graph result was dropped without an error")
	}
}

func TestStatementsLoseTheirTrailingSemicolons(t *testing.T) {
	for in, want := range map[string]string{
		"RETURN 1;":         "RETURN 1",
		"RETURN ';' ;\n\t;": "RETURN ';'",
	} {
		if got := trimStatement(in); got != want {
			t.Errorf("%q: got %q", in, got)
		}
	}
}

func TestNeo4jErrorsMapToKinds(t *testing.T) {
	var we *wire.Error
	q := queryError(context.Background(), &neo4j.Neo4jError{Code: "Neo.ClientError.Statement.SyntaxError", Msg: "bad"})
	if !errors.As(q, &we) || we.Kind != wire.KindQuery || *we.Code != "Neo.ClientError.Statement.SyntaxError" {
		t.Fatalf("got %#v", q)
	}
	auth := connectError(context.Background(), &neo4j.Neo4jError{Code: "Neo.ClientError.Security.Unauthorized", Msg: "no"}, false)
	if !errors.As(auth, &we) || we.Kind != wire.KindAuth {
		t.Fatalf("got %#v", auth)
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if c := queryError(ctx, errors.New("read: context canceled")); !errors.As(c, &we) || we.Kind != wire.KindCancelled {
		t.Fatalf("got %#v", c)
	}
	if queryError(context.Background(), nil) != nil {
		t.Fatal("nil error became an error")
	}
}

func TestPositionalParametersAreRefusedBeforeAnythingRuns(t *testing.T) {
	_, _, err := (&neoConn{}).Execute(context.Background(), wire.ExecuteParams{Text: "RETURN 1"}, []any{int64(1)})
	var we *wire.Error
	if !errors.As(err, &we) || we.Kind != wire.KindUnsupported {
		t.Fatalf("got %v", err)
	}
}

// Live check against a real server: DATAGREP_NEO4J="host:port user password".
func live(t *testing.T) rpc.Conn {
	spec := strings.Fields(os.Getenv("DATAGREP_NEO4J"))
	if len(spec) != 3 {
		t.Skip("DATAGREP_NEO4J not set")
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

func drain(t *testing.T, cur rpc.Cursor, maxRows uint32) [][]any {
	t.Helper()
	var all [][]any
	for {
		rows, done, err := cur.Fetch(context.Background(), wire.FetchParams{MaxRows: maxRows, MaxBytes: 1 << 20})
		if err != nil {
			t.Fatal(err)
		}
		if len(rows) > int(maxRows) {
			t.Fatalf("%d rows for a %d-row fetch", len(rows), maxRows)
		}
		all = append(all, rows...)
		if done {
			// The rpc server fetches once more after done, until a fetch comes back empty.
			if again, done, err := cur.Fetch(context.Background(), wire.FetchParams{MaxRows: maxRows}); len(again) != 0 || !done || err != nil {
				t.Fatalf("a fetch after done: %v %v %v", again, done, err)
			}
			cur.Close()
			return all
		}
	}
}

func run(t *testing.T, c rpc.Conn, stmt string) ([][]any, wire.Shape) {
	t.Helper()
	cur, shape, err := c.Execute(context.Background(), wire.ExecuteParams{Text: stmt}, nil)
	if err != nil {
		t.Fatalf("%s: %v", stmt, err)
	}
	if cur == nil {
		return nil, shape
	}
	return drain(t, cur, 300), shape
}

func marker(name string) string { return fmt.Sprintf("Dg%s%d", name, time.Now().UnixNano()) }

func TestLiveStreamsAndTypes(t *testing.T) {
	c := live(t)
	if rows, _ := run(t, c, "UNWIND range(1, 10000) AS x RETURN x"); len(rows) != 10000 {
		t.Fatalf("got %d rows", len(rows))
	}
	rows, shape := run(t, c, `RETURN 1 AS i, 1.5 AS f, 'x' AS s, true AS b, [1, 'a'] AS l, {k: 1} AS m,
		date('1970-01-03') AS d, localdatetime('2024-01-01T12:00:00') AS ldt,
		datetime('2024-01-01T12:00:00[Asia/Jakarta]') AS dt, duration('P1M2DT3S') AS dur, null AS n`)
	want := `[[1,1.5,"x",true,[1,"a"],[["k",1]],2,{"us":1704110400000000,"tz":"naive"},` +
		`{"us":1704085200000000,"tz":"Asia/Jakarta"},[1,2,3000000000],null]]`
	if got := jsonOf(rows); got != want {
		t.Fatalf("got  %s\nwant %s\n(shape %+v)", got, want, shape.Fields)
	}
}

func TestLiveGraphResultsCarryNodesEdgesAndPaths(t *testing.T) {
	c := live(t)
	label := marker("Graph")
	run(t, c, "CREATE (:"+label+" {name: 'a'})-[:LINK {w: 1}]->(:"+label+" {name: 'b'})-[:LINK {w: 2}]->(:"+label+" {name: 'c'})")
	t.Cleanup(func() { run(t, c, "MATCH (n:"+label+") DETACH DELETE n") })

	rows, shape := run(t, c, "MATCH p = (:"+label+" {name: 'a'})-[*2]->() RETURN p")
	if shape.Kind != "graph" {
		t.Fatalf("shape %+v", shape)
	}
	nodes, edges := 0, 0
	for _, r := range rows {
		switch r[0] {
		case "node":
			nodes++
		case "edge":
			edges++
		}
	}
	if nodes != 3 || edges != 2 {
		t.Fatalf("%d nodes and %d edges: %s", nodes, edges, jsonOf(rows))
	}
	// Two rows of a single-row fetch hold one element each, and a repeated node is sent once.
	cur, _, err := c.Execute(context.Background(), wire.ExecuteParams{Text: "MATCH (a:" + label + ")-[r]->(b) RETURN a, r, b"}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if got := len(drain(t, cur, 1)); got != 5 {
		t.Fatalf("%d elements, want 3 nodes and 2 edges", got)
	}
	rows, shape = run(t, c, "MATCH (n:"+label+") RETURN n.name AS name, n ORDER BY name")
	if shape.Kind != "table" || len(rows) != 3 || rows[0][0] != "a" {
		t.Fatalf("a mixed result is a table: %+v %s", shape, jsonOf(rows))
	}
}

func TestLiveReadOnlyIsEnforcedByTheServer(t *testing.T) {
	c := live(t)
	ctx := context.Background()
	label := marker("Ro")
	t.Cleanup(func() {
		c.SetReadOnly(ctx, false)
		run(t, c, "MATCH (n:"+label+") DETACH DELETE n")
	})
	run(t, c, "CREATE (:"+label+" {v: 1})")
	if e, _ := c.SetReadOnly(ctx, true); e != wire.EnforcementServer {
		t.Fatalf("enforcement %q", e)
	}
	for _, stmt := range []string{
		"CREATE (:" + label + " {v: 2})",
		"MATCH (n:" + label + ") SET n.v = 3",
		"MATCH (n:" + label + ") DETACH DELETE n",
		"MERGE (:" + label + " {v: 4})",
		"CALL db.createLabel('" + label + "Made')",
		"CREATE INDEX " + strings.ToLower(label) + " FOR (n:" + label + ") ON (n.v)",
		"CALL { CREATE (:" + label + " {v: 5}) } IN TRANSACTIONS",
	} {
		cur, _, err := c.Execute(ctx, wire.ExecuteParams{Text: stmt}, nil)
		if err == nil && cur != nil {
			_, _, err = cur.Fetch(ctx, wire.FetchParams{MaxRows: 10, MaxBytes: 1 << 20})
			cur.Close()
		}
		var we *wire.Error
		if !errors.As(err, &we) || we.Kind != wire.KindQuery {
			t.Fatalf("%s: got %v", stmt, err)
		}
	}
	c.SetReadOnly(ctx, false)
	if rows, _ := run(t, c, "MATCH (n:"+label+") RETURN n.v ORDER BY n.v"); jsonOf(rows) != `[[1]]` {
		t.Fatalf("a write got through: %s", jsonOf(rows))
	}
	if rows, _ := run(t, c, "CALL db.labels() YIELD label WHERE label = '"+label+"Made' RETURN label"); len(rows) != 0 {
		t.Fatalf("a label was created: %s", jsonOf(rows))
	}
}

func TestLiveCancelStopsTheServerTransactionAndTheConnectionRecovers(t *testing.T) {
	c := live(t)
	tag := marker("Cancel")
	running := "SHOW TRANSACTIONS YIELD currentQuery WHERE currentQuery CONTAINS '" + tag + "' AND NOT currentQuery CONTAINS 'SHOW' RETURN currentQuery"
	ctx, cancel := context.WithCancel(context.Background())
	seen := make(chan int, 1)
	time.AfterFunc(500*time.Millisecond, func() {
		rows, _ := run(t, c, running)
		seen <- len(rows)
		cancel()
	})
	start := time.Now()
	cur, _, err := c.Execute(ctx, wire.ExecuteParams{Text: "UNWIND range(1, 4000000000) AS x WITH x WHERE x < 0 RETURN count(x) AS " + tag}, nil)
	if err == nil {
		_, _, err = cur.Fetch(ctx, wire.FetchParams{MaxRows: 10, MaxBytes: 1 << 20})
		cur.Close()
	}
	var we *wire.Error
	if !errors.As(err, &we) || we.Kind != wire.KindCancelled {
		t.Fatalf("got %v", err)
	}
	if waited := time.Since(start); waited > 5*time.Second {
		t.Fatalf("cancel took %v", waited)
	}
	if n := <-seen; n != 1 {
		t.Fatalf("the server ran %d matching transactions before the cancel, want 1", n)
	}
	deadline := time.Now().Add(10 * time.Second)
	for {
		rows, _ := run(t, c, running)
		if len(rows) == 0 {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("the server still runs the query after cancel: %s", jsonOf(rows))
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
	label := marker("Cat")
	run(t, c, "CREATE (:"+label+" {name: 'x', age: 3})-[:"+strings.ToUpper(label)+" {since: 2020}]->(:"+label+" {name: 'y'})")
	t.Cleanup(func() { run(t, c, "MATCH (n:"+label+") DETACH DELETE n") })
	prefix := label
	nodes, err := c.Children(ctx, wire.ChildrenParams{Prefix: &prefix, Limit: 10})
	if err != nil || len(nodes) != 1 || nodes[0].Path[0] != label || nodes[0].Kind != wire.KindTable {
		t.Fatalf("labels: %+v %v", nodes, err)
	}
	prefix = strings.ToUpper(label)
	nodes, err = c.Children(ctx, wire.ChildrenParams{Prefix: &prefix, Limit: 10})
	if err != nil || len(nodes) != 1 || nodes[0].Kind != wire.KindOther {
		t.Fatalf("relationship types: %+v %v", nodes, err)
	}
	props, err := c.Children(ctx, wire.ChildrenParams{Path: []string{label}, Limit: 10})
	if err != nil || jsonOf(props) != fmt.Sprintf(`[{"path":["%s","age"],"kind":"Column","has_children":false},{"path":["%s","name"],"kind":"Column","has_children":false}]`, label, label) {
		t.Fatalf("properties: %s %v", jsonOf(props), err)
	}
	d, err := c.Describe(ctx, []string{label})
	if err != nil || len(d.Fields) != 2 || d.Fields[0].Logical != wire.I64 || !d.Fields[0].Nullable || d.Fields[1].Nullable {
		t.Fatalf("describe: %+v %v", d, err)
	}
	rel, err := c.Describe(ctx, []string{strings.ToUpper(label)})
	if err != nil || len(rel.Fields) != 1 || rel.Fields[0].Name != "since" {
		t.Fatalf("describe a type: %+v %v", rel, err)
	}
}
