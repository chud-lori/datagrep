package main

import (
	"context"
	"encoding/json"
	"fmt"
	"math/big"
	"time"

	"cloud.google.com/go/bigquery"
	"cloud.google.com/go/civil"
	"google.golang.org/api/iterator"

	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

// logicalFor maps a column onto the parent's logical types; records and repeated fields travel as JSON.
func logicalFor(f *bigquery.FieldSchema) string {
	if f.Repeated {
		return wire.JSON
	}
	switch f.Type {
	case bigquery.IntegerFieldType:
		return wire.I64
	case bigquery.FloatFieldType:
		return wire.F64
	case bigquery.NumericFieldType, bigquery.BigNumericFieldType:
		return wire.Decimal
	case bigquery.BooleanFieldType:
		return wire.Bool
	case bigquery.BytesFieldType:
		return wire.Bytes
	case bigquery.DateFieldType:
		return wire.Date
	case bigquery.TimeFieldType:
		return wire.Time
	case bigquery.DateTimeFieldType, bigquery.TimestampFieldType:
		return wire.Timestamp
	case bigquery.JSONFieldType, bigquery.RecordFieldType:
		return wire.JSON
	}
	return wire.Str
}

func fields(schema bigquery.Schema) []wire.Field {
	out := make([]wire.Field, len(schema))
	for i, f := range schema {
		native := string(f.Type)
		if f.Repeated {
			native = "ARRAY<" + native + ">"
		}
		out[i] = wire.Field{Name: f.Name, Logical: logicalFor(f), Nullable: !f.Required, NativeType: &native}
	}
	return out
}

type cursor struct {
	it *bigquery.RowIterator
	// The first row, read early because the iterator learns its schema only then.
	first   []bigquery.Value
	pending bool
	done    bool
}

func newCursor(it *bigquery.RowIterator) (*cursor, error) {
	cur := &cursor{it: it}
	switch err := it.Next(&cur.first); {
	case err == iterator.Done:
		cur.done = true
	case err != nil:
		return nil, err
	default:
		cur.pending = true
	}
	return cur, nil
}

func (c *cursor) Fetch(ctx context.Context, hint wire.FetchParams) ([][]any, bool, error) {
	deadline := time.Now().Add(time.Duration(hint.TargetMs) * time.Millisecond)
	var out [][]any
	size := 0
	for len(out) < int(hint.MaxRows) {
		if len(out) > 0 && (size >= int(hint.MaxBytes) || (hint.TargetMs > 0 && time.Now().After(deadline))) {
			return out, false, nil
		}
		var row []bigquery.Value
		switch {
		case c.pending:
			row, c.pending = c.first, false
		case c.done:
			return out, true, nil
		default:
			switch err := c.it.Next(&row); {
			case err == iterator.Done:
				c.done = true
				return out, true, nil
			case err != nil:
				return nil, false, queryError(ctx, err)
			}
		}
		cells := make([]any, len(row))
		for i, v := range row {
			cells[i] = encodeCell(c.it.Schema[i], v)
			size += cellSize(v)
		}
		out = append(out, cells)
	}
	return out, false, nil
}

func (c *cursor) Close() error { return nil }

func cellSize(v bigquery.Value) int {
	switch x := v.(type) {
	case string:
		return len(x)
	case []byte:
		return len(x)
	case []bigquery.Value:
		return 16 * len(x)
	}
	return 8
}

func encodeCell(f *bigquery.FieldSchema, v bigquery.Value) any {
	if v == nil {
		return nil
	}
	switch logicalFor(f) {
	case wire.I64:
		if n, ok := v.(int64); ok {
			return n
		}
	case wire.F64:
		if x, ok := v.(float64); ok {
			return wire.EncodeFloat(x)
		}
	case wire.Bool:
		if b, ok := v.(bool); ok {
			return b
		}
	case wire.Decimal:
		if r, ok := v.(*big.Rat); ok {
			if f.Type == bigquery.BigNumericFieldType {
				return bigquery.BigNumericString(r)
			}
			return bigquery.NumericString(r)
		}
	case wire.Bytes:
		if b, ok := v.([]byte); ok {
			return wire.EncodeBytes(b)
		}
	case wire.Date:
		if d, ok := v.(civil.Date); ok {
			return wire.EncodeDate(d.In(time.UTC))
		}
	case wire.Time:
		if t, ok := v.(civil.Time); ok {
			return int64(((t.Hour*60+t.Minute)*60+t.Second))*int64(time.Second) + int64(t.Nanosecond)
		}
	case wire.Timestamp:
		switch t := v.(type) {
		case time.Time:
			return wire.EncodeTimestamp(t, "utc")
		case civil.DateTime:
			return wire.EncodeTimestamp(t.In(time.UTC), "naive")
		}
	case wire.JSON:
		if s, ok := v.(string); ok && !f.Repeated && f.Type == bigquery.JSONFieldType {
			return s
		}
		if b, err := json.Marshal(plain(f, v, true)); err == nil {
			return string(b)
		}
	case wire.Str:
		if s, ok := v.(string); ok {
			return s
		}
	}
	return wire.Tagged("str", fmt.Sprint(v))
}

// plain turns records into objects keyed by field name and keeps scalars printable, for JSON.
func plain(f *bigquery.FieldSchema, v bigquery.Value, top bool) any {
	switch x := v.(type) {
	case nil:
		return nil
	case []bigquery.Value:
		if f.Repeated && top {
			out := make([]any, len(x))
			for i, e := range x {
				out[i] = plain(f, e, false)
			}
			return out
		}
		if f.Type == bigquery.RecordFieldType {
			out := make(map[string]any, len(x))
			for i, e := range x {
				if i < len(f.Schema) {
					out[f.Schema[i].Name] = plain(f.Schema[i], e, true)
				}
			}
			return out
		}
	case *big.Rat:
		return bigquery.NumericString(x)
	case civil.Date, civil.Time, civil.DateTime:
		return fmt.Sprint(x)
	case time.Time:
		return x.UTC().Format(time.RFC3339Nano)
	case string:
		if f.Type == bigquery.JSONFieldType {
			return json.RawMessage(x)
		}
	}
	return v
}
