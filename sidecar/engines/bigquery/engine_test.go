package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math/big"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"cloud.google.com/go/bigquery"
	"cloud.google.com/go/civil"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/secret"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

func wantConfigError(t *testing.T, err error, mustNotContain ...string) {
	t.Helper()
	var we *wire.Error
	if !errors.As(err, &we) || we.Kind != wire.KindConfig {
		t.Fatalf("want a config error, got %v", err)
	}
	for _, s := range mustNotContain {
		if strings.Contains(err.Error(), s) {
			t.Fatalf("%q leaked into %v", s, err)
		}
	}
}

func TestSettingsNeedAProjectAndAPositiveByteCap(t *testing.T) {
	s, err := parseSettings(wire.ConnectParams{Config: map[string]any{
		"project": "my-project", "dataset": "sales", "location": "EU", "maximum_bytes_billed": "1000000",
	}})
	if err != nil || s != (settings{"my-project", "sales", "EU", 1000000}) {
		t.Fatalf("%+v %v", s, err)
	}
	if s, err := parseSettings(wire.ConnectParams{Config: map[string]any{"project": "p"}}); err != nil || s.maxBytesBilled != 0 {
		t.Fatalf("the cap is on by default: %+v %v", s, err)
	}
	for _, cfg := range []map[string]any{
		{"dataset": "sales"},
		{"project": "p", "maximum_bytes_billed": "0"},
		{"project": "p", "maximum_bytes_billed": "-5"},
		{"project": "p", "maximum_bytes_billed": "10GB"},
	} {
		_, err := parseSettings(wire.ConnectParams{Config: cfg})
		wantConfigError(t, err)
	}
}

func TestCredentialsComeFromTheKeyPathOrApplicationDefaults(t *testing.T) {
	opts, err := clientOptions(wire.ConnectParams{}, "")
	if err != nil || len(opts) != 0 {
		t.Fatalf("without a key path Application Default Credentials apply: %v %v", opts, err)
	}
	key := filepath.Join(t.TempDir(), "sa.json")
	if err := os.WriteFile(key, []byte(`{"type":"service_account"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	opts, err = clientOptions(wire.ConnectParams{Secrets: map[string]secret.Secret{"password": secret.New(key)}}, "")
	if err != nil || len(opts) != 1 {
		t.Fatalf("%v %v", opts, err)
	}
	missing := filepath.Join(t.TempDir(), "secret-dir-23", "sa.json")
	_, err = clientOptions(wire.ConnectParams{Secrets: map[string]secret.Secret{"password": secret.New(missing)}}, "")
	wantConfigError(t, err, "secret-dir-23")
}

func TestOnlyALoopbackEmulatorIsReachedOverPlainHTTP(t *testing.T) {
	for _, host := range []string{"127.0.0.1:9050", "localhost:9050", "[::1]:9050"} {
		if opts, err := clientOptions(wire.ConnectParams{}, host); err != nil || len(opts) != 2 {
			t.Errorf("%s: %v %v", host, opts, err)
		}
	}
	for _, host := range []string{"bigquery.example.com:80", "10.0.0.8:9050", "127.0.0.1", "localhost.example.com:9050"} {
		_, err := clientOptions(wire.ConnectParams{}, host)
		wantConfigError(t, err)
	}
}

func TestColumnTypesMapOntoLogicalTypes(t *testing.T) {
	for _, c := range []struct {
		f    bigquery.FieldSchema
		want string
	}{
		{bigquery.FieldSchema{Type: bigquery.IntegerFieldType}, wire.I64},
		{bigquery.FieldSchema{Type: bigquery.FloatFieldType}, wire.F64},
		{bigquery.FieldSchema{Type: bigquery.NumericFieldType}, wire.Decimal},
		{bigquery.FieldSchema{Type: bigquery.BigNumericFieldType}, wire.Decimal},
		{bigquery.FieldSchema{Type: bigquery.BooleanFieldType}, wire.Bool},
		{bigquery.FieldSchema{Type: bigquery.StringFieldType}, wire.Str},
		{bigquery.FieldSchema{Type: bigquery.BytesFieldType}, wire.Bytes},
		{bigquery.FieldSchema{Type: bigquery.DateFieldType}, wire.Date},
		{bigquery.FieldSchema{Type: bigquery.TimeFieldType}, wire.Time},
		{bigquery.FieldSchema{Type: bigquery.DateTimeFieldType}, wire.Timestamp},
		{bigquery.FieldSchema{Type: bigquery.TimestampFieldType}, wire.Timestamp},
		{bigquery.FieldSchema{Type: bigquery.JSONFieldType}, wire.JSON},
		{bigquery.FieldSchema{Type: bigquery.RecordFieldType}, wire.JSON},
		{bigquery.FieldSchema{Type: bigquery.IntegerFieldType, Repeated: true}, wire.JSON},
		{bigquery.FieldSchema{Type: bigquery.GeographyFieldType}, wire.Str},
	} {
		if got := logicalFor(&c.f); got != c.want {
			t.Errorf("%+v: got %s, want %s", c.f, got, c.want)
		}
	}
}

func TestCellsEncodeForTheirDeclaredType(t *testing.T) {
	rec := &bigquery.FieldSchema{Type: bigquery.RecordFieldType, Schema: bigquery.Schema{
		{Name: "n", Type: bigquery.IntegerFieldType}, {Name: "s", Type: bigquery.StringFieldType},
	}}
	at := time.Date(2024, 1, 1, 5, 0, 0, 0, time.UTC)
	for _, c := range []struct {
		f    *bigquery.FieldSchema
		v    bigquery.Value
		want string
	}{
		{&bigquery.FieldSchema{Type: bigquery.IntegerFieldType}, int64(-7), `-7`},
		{&bigquery.FieldSchema{Type: bigquery.FloatFieldType}, 1.5, `1.5`},
		{&bigquery.FieldSchema{Type: bigquery.NumericFieldType}, big.NewRat(31, 10), `"3.100000000"`},
		{&bigquery.FieldSchema{Type: bigquery.BytesFieldType}, []byte("hi"), `"aGk="`},
		{&bigquery.FieldSchema{Type: bigquery.DateFieldType}, civil.Date{Year: 1970, Month: 1, Day: 3}, `2`},
		{&bigquery.FieldSchema{Type: bigquery.TimeFieldType}, civil.Time{Hour: 1, Nanosecond: 5}, `3600000000005`},
		{&bigquery.FieldSchema{Type: bigquery.TimestampFieldType}, at, `{"us":1704085200000000,"tz":"utc"}`},
		{&bigquery.FieldSchema{Type: bigquery.DateTimeFieldType}, civil.DateTimeOf(at), `{"us":1704085200000000,"tz":"naive"}`},
		{&bigquery.FieldSchema{Type: bigquery.JSONFieldType}, `{"a":1}`, `"{\"a\":1}"`},
		{rec, []bigquery.Value{int64(1), "x"}, `"{\"n\":1,\"s\":\"x\"}"`},
		{&bigquery.FieldSchema{Type: bigquery.IntegerFieldType, Repeated: true}, []bigquery.Value{int64(1), nil}, `"[1,null]"`},
		{&bigquery.FieldSchema{Type: bigquery.IntegerFieldType}, "oops", `{"$t":"str","v":"oops"}`},
	} {
		b, _ := json.Marshal(encodeCell(c.f, c.v))
		if string(b) != c.want {
			t.Errorf("%s %v: got %s, want %s", c.f.Type, c.v, b, c.want)
		}
	}
}

// Live check against the BigQuery emulator: DATAGREP_BIGQUERY="host:port project", with a dataset named sales.
func live(t *testing.T) rpc.Conn {
	spec := strings.Fields(os.Getenv("DATAGREP_BIGQUERY"))
	if len(spec) != 2 {
		t.Skip("DATAGREP_BIGQUERY not set")
	}
	t.Setenv("BIGQUERY_EMULATOR_HOST", spec[0])
	c, _, err := engine{}.Connect(context.Background(), wire.ConnectParams{
		Config: map[string]any{"project": spec[1], "dataset": "sales"},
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

func TestLiveTypesAndParameters(t *testing.T) {
	c := live(t)
	got, _ := json.Marshal(exec(t, c, `SELECT 1 AS i, 1.5 AS f, TRUE AS b, 'x' AS s, b'hi' AS bs,
		DATE '1970-01-03' AS d, TIMESTAMP '2024-01-01 05:00:00+00' AS ts, CAST(NULL AS STRING) AS n, ? + 1 AS p`, int64(41)))
	want := `[[1,1.5,true,"x","aGk=",2,{"us":1704085200000000,"tz":"utc"},null,42]]`
	if string(got) != want {
		t.Fatalf("got  %s\nwant %s", got, want)
	}
}

func TestLiveWritesRoundTripAndReadsUseTheDefaultDataset(t *testing.T) {
	c := live(t)
	table := fmt.Sprintf("dg_rt_%d", time.Now().UnixNano())
	exec(t, c, "CREATE TABLE sales."+table+" (x INT64, s STRING)")
	exec(t, c, "INSERT INTO sales."+table+" (x, s) VALUES (1, 'a'), (2, 'b')")
	rows := exec(t, c, "SELECT x, s FROM "+table+" ORDER BY x")
	if got, _ := json.Marshal(rows); string(got) != `[[1,"a"],[2,"b"]]` {
		t.Fatalf("got %s", got)
	}
	exec(t, c, "DROP TABLE sales."+table)
}

func TestLiveCatalog(t *testing.T) {
	c := live(t)
	ctx := context.Background()
	table := fmt.Sprintf("dg_cat_%d", time.Now().UnixNano())
	exec(t, c, "CREATE TABLE sales."+table+" (id INT64, name STRING)")
	t.Cleanup(func() { c.Execute(ctx, wire.ExecuteParams{Text: "DROP TABLE sales." + table}, nil) })
	prefix := "sal"
	ds, err := c.Children(ctx, wire.ChildrenParams{Prefix: &prefix, Limit: 10})
	if err != nil || len(ds) != 1 || ds[0].Path[0] != "sales" || ds[0].Kind != wire.KindSchema {
		t.Fatalf("datasets: %+v %v", ds, err)
	}
	prefix = table
	tables, err := c.Children(ctx, wire.ChildrenParams{Path: []string{"sales"}, Prefix: &prefix, Limit: 10})
	if err != nil || len(tables) != 1 || tables[0].Kind != wire.KindTable {
		t.Fatalf("tables: %+v %v", tables, err)
	}
	cols, err := c.Children(ctx, wire.ChildrenParams{Path: []string{"sales", table}, Limit: 1})
	if err != nil || len(cols) != 1 || cols[0].Path[2] != "id" {
		t.Fatalf("columns: %+v %v", cols, err)
	}
	d, err := c.Describe(ctx, []string{"sales", table})
	if err != nil || len(d.Fields) != 2 || d.Fields[0].Logical != wire.I64 || d.Fields[1].Logical != wire.Str {
		t.Fatalf("describe: %+v %v", d, err)
	}
	if _, err := c.Describe(ctx, []string{"sales", "nope"}); err == nil {
		t.Fatal("described a table that does not exist")
	}
}
