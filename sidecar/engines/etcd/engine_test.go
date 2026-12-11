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

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

func jsonOf(v any) string {
	b, _ := json.Marshal(v)
	return string(b)
}

// The same inputs crates/datagrep-lang/src/etcd.rs classifies; the two parsers must agree.
func TestCommandsParseAsTheClassifierReadsThem(t *testing.T) {
	type want struct {
		ok  bool
		key string
		end end
	}
	for in, w := range map[string]want{
		"get app/a":         {true, "app/a", endKey},
		"GET app/a":         {true, "app/a", endKey},
		"get app/ --prefix": {true, "app/", endPrefix},
		"get app/a app/z":   {true, "app/a", endBefore},
		"get app/ --prefix --keys-only --limit=10 --rev=4": {true, "app/", endPrefix},
		`get "app/with space"`:                             {true, "app/with space", endKey},
		`get "--prefix"`:                                   {true, "--prefix", endKey},
		`get app/a ""`:                                     {true, "app/a", endKey},
		`get app/a "\x00"`:                                 {true, "app/a", endFromKey},
		"get app/a --from-key":                             {true, "app/a", endFromKey},
		`get "app/a \"b\" \\c"`:                            {true, `app/a "b" \c`, endKey},
		`get 'it\'s'`:                                      {true, "it's", endKey},
		`get a"b c"d`:                                      {true, "ab cd", endKey},
		`get "\x41\q"`:                                     {true, "Aq", endKey},
		"get":                                              {},
		"get a b c":                                        {},
		"get a --prefix --from-key":                        {},
		"get a b --prefix":                                 {},
		"get a --limit 5":                                  {},
		"get a --limit=x":                                  {},
		"get a --rev=99999999999999999999":                 {},
		"get a --print-value-only":                         {},
		"get a --prefix=true":                              {},
		`get "a`:                                           {},
		"get \"\\é\"":                                      {},
	} {
		argv, err := tokenize(in)
		var r keyRange
		ok := err == nil && len(argv) > 0 && asciiLower(argv[0].value) == "get" && !argv[0].quoted
		if ok {
			r, ok = parseRange(argv[1:], getFlags, getValueFlags)
		}
		if ok != w.ok || (ok && (r.key != w.key || r.end != w.end)) {
			t.Errorf("%q: got ok=%v %q %v, want %+v", in, ok, r.key, r.end, w)
		}
	}
}

func TestCommandsSplitOnePerLineOutsideQuotes(t *testing.T) {
	got := commands("# @limit 5\nget app/a\nput app/b \"two\nlines\"\n  # note\n\n")
	if jsonOf(got) != `["get app/a","put app/b \"two\nlines\""]` {
		t.Fatalf("got %s", jsonOf(got))
	}
}

func TestRangesEndWhereEtcdExpects(t *testing.T) {
	for _, c := range []struct {
		r          keyRange
		start, end string
	}{
		{keyRange{key: "app/", end: endPrefix}, "app/", "app0"},
		{keyRange{key: "", end: endPrefix}, "\x00", "\x00"},
		{keyRange{key: "a", end: endFromKey}, "a", "\x00"},
		{keyRange{key: "a", end: endBefore, before: "b"}, "a", "b"},
		{keyRange{key: "a", end: endKey}, "a", ""},
	} {
		if c.r.start() != c.start || c.r.rangeEnd() != c.end {
			t.Errorf("%+v: got %q..%q", c.r, c.r.start(), c.r.rangeEnd())
		}
	}
}

func TestValuesThatAreNotTextTravelAsBytes(t *testing.T) {
	if got := jsonOf(text([]byte("héllo"))); got != `"héllo"` {
		t.Fatalf("got %s", got)
	}
	if got := jsonOf(text([]byte{0xff, 0})); got != `{"$t":"bytes","v":"/wA="}` {
		t.Fatalf("got %s", got)
	}
}

func TestTLSFilesNeedTLSAndAClientCertNeedsItsKey(t *testing.T) {
	for _, cfg := range []map[string]any{
		{"host": "127.0.0.1", "port": float64(1), "tls_ca": "ca.pem"},
		{"host": "127.0.0.1", "port": float64(1), "tls": true, "tls_cert": "c.pem"},
		{"host": "127.0.0.1", "port": float64(1), "tls": true, "tls_ca": "/nonexistent/ca.pem"},
	} {
		_, _, err := engine{}.Connect(context.Background(), wire.ConnectParams{Config: cfg})
		var we *wire.Error
		if !errors.As(err, &we) || we.Kind != wire.KindConfig {
			t.Errorf("%v: got %v", cfg, err)
		}
	}
}

// Live check against a real server: DATAGREP_ETCD="host:port".
func live(t *testing.T) rpc.Conn {
	spec := strings.Fields(os.Getenv("DATAGREP_ETCD"))
	if len(spec) != 1 {
		t.Skip("DATAGREP_ETCD not set")
	}
	host, portText, _ := net.SplitHostPort(spec[0])
	port, _ := net.LookupPort("tcp", portText)
	c, _, err := engine{}.Connect(context.Background(), wire.ConnectParams{
		Config: map[string]any{"host": host, "port": float64(port)},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Close() })
	return c
}

func run(t *testing.T, c rpc.Conn, cmd string, maxRows uint32) ([][]any, wire.Shape) {
	t.Helper()
	cur, shape, err := c.Execute(context.Background(), wire.ExecuteParams{Text: cmd, FetchRows: maxRows}, nil)
	if err != nil {
		t.Fatalf("%s: %v", cmd, err)
	}
	if cur == nil {
		return nil, shape
	}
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
			return all, shape
		}
	}
}

func prefix(name string) string { return fmt.Sprintf("dg/%s/%d/", name, time.Now().UnixNano()) }

func TestLiveGetPutDelAndPaging(t *testing.T) {
	c := live(t)
	p := prefix("kv")
	t.Cleanup(func() { run(t, c, "del "+p+" --prefix", 10) })
	for i := range 25 {
		run(t, c, fmt.Sprintf("put %sk%02d v%d", p, i, i), 10)
	}
	run(t, c, `put "`+p+`bin" "\xff"`, 10)
	rows, shape := run(t, c, "get "+p+" --prefix", 7)
	if shape.Kind != "pairs" || len(rows) != 26 || rows[0][0] != p+"bin" || rows[1][1] != "v0" {
		t.Fatalf("%+v %s", shape, jsonOf(rows))
	}
	if rows, _ := run(t, c, "get "+p+"k00 "+p+"k05", 2); len(rows) != 5 {
		t.Fatalf("a range got %d keys", len(rows))
	}
	if rows, _ := run(t, c, "get "+p+" --prefix --limit=3 --keys-only", 2); jsonOf(rows) !=
		fmt.Sprintf(`[["%sbin",{"$t":"absent","v":null}],["%sk00",{"$t":"absent","v":null}],["%sk01",{"$t":"absent","v":null}]]`, p, p, p) {
		t.Fatalf("got %s", jsonOf(rows))
	}
	if rows, _ := run(t, c, "get "+p+"k07", 10); jsonOf(rows) != fmt.Sprintf(`[["%sk07","v7"]]`, p) {
		t.Fatalf("got %s", jsonOf(rows))
	}
	_, shape = run(t, c, "del "+p+"k1 "+p+"k2", 10)
	if *shape.Affected != 10 {
		t.Fatalf("deleted %d", *shape.Affected)
	}
	for _, cmd := range []string{"txn", "lease grant 10", "compaction 1", "watch " + p, "get a\nget b"} {
		if _, _, err := c.Execute(context.Background(), wire.ExecuteParams{Text: cmd}, nil); err == nil {
			t.Fatalf("%q ran", cmd)
		}
	}
}

func TestLiveReadOnlyRefusesPutAndDelBeforeSendingThem(t *testing.T) {
	c := live(t)
	ctx := context.Background()
	p := prefix("ro")
	run(t, c, "put "+p+"a 1", 10)
	t.Cleanup(func() {
		c.SetReadOnly(ctx, false)
		run(t, c, "del "+p+" --prefix", 10)
	})
	before, _ := c.(*etcdConn).cli.Get(ctx, "any")
	if e, _ := c.SetReadOnly(ctx, true); e != wire.EnforcementClient {
		t.Fatalf("enforcement %q", e)
	}
	for _, cmd := range []string{"put " + p + "a 2", "del " + p + "a", "del " + p + " --prefix"} {
		_, _, err := c.Execute(ctx, wire.ExecuteParams{Text: cmd}, nil)
		var we *wire.Error
		if !errors.As(err, &we) || we.Kind != wire.KindQuery {
			t.Fatalf("%s: got %v", cmd, err)
		}
	}
	after, _ := c.(*etcdConn).cli.Get(ctx, "any")
	if before.Header.Revision != after.Header.Revision {
		t.Fatalf("the store revision moved from %d to %d", before.Header.Revision, after.Header.Revision)
	}
	if rows, _ := run(t, c, "get "+p+"a", 10); jsonOf(rows) != fmt.Sprintf(`[["%sa","1"]]`, p) {
		t.Fatalf("got %s", jsonOf(rows))
	}
}

func TestLiveCatalog(t *testing.T) {
	c := live(t)
	ctx := context.Background()
	p := prefix("cat")
	run(t, c, "put "+p+"a 1", 10)
	run(t, c, "put "+p+"b 2", 10)
	t.Cleanup(func() { run(t, c, "del "+p+" --prefix", 10) })
	scoped := &etcdConn{cli: c.(*etcdConn).cli, prefix: p}
	nodes, err := scoped.Children(ctx, wire.ChildrenParams{Limit: 10})
	if err != nil || jsonOf(nodes) != fmt.Sprintf(`[{"path":["%sa"],"kind":"Table","has_children":false},{"path":["%sb"],"kind":"Table","has_children":false}]`, p, p) {
		t.Fatalf("%s %v", jsonOf(nodes), err)
	}
	d, err := scoped.Describe(ctx, []string{p + "a"})
	if err != nil || d.Extra[0] != [2]string{"version", "1"} {
		t.Fatalf("%+v %v", d, err)
	}
}
