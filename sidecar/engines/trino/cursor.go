package main

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"slices"
	"strings"
	"time"

	"github.com/trinodb/trino-go-client/trino"

	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

type column struct {
	native  string
	logical string
}

// logicalFor maps a Trino type name, such as `timestamp(3) with time zone`, onto the parent's logical types.
func logicalFor(native string) string {
	t := strings.ToLower(native)
	base := t
	if i := strings.IndexAny(t, "( "); i >= 0 {
		base = t[:i]
	}
	switch base {
	case "boolean":
		return wire.Bool
	case "tinyint", "smallint", "integer", "bigint":
		return wire.I64
	case "real", "double":
		return wire.F64
	case "decimal", "number":
		return wire.Decimal
	case "varbinary":
		return wire.Bytes
	case "json":
		return wire.JSON
	case "date":
		return wire.Date
	case "uuid":
		return wire.UUID
	case "array":
		return wire.Array
	case "map", "row":
		return wire.JSON
	case "time":
		if strings.HasSuffix(t, "with time zone") {
			return wire.Str
		}
		return wire.Time
	case "timestamp":
		return wire.Timestamp
	}
	return wire.Str
}

type cursor struct {
	rows *sql.Rows
	// The read-only transaction the statement runs in, ended with the cursor.
	tx   *sql.Tx
	cols []column
	dest []any
}

func newCursor(rows *sql.Rows, tx *sql.Tx) (*cursor, []wire.Field, error) {
	cur := &cursor{rows: rows, tx: tx}
	types, err := rows.ColumnTypes()
	if err != nil {
		return cur, nil, err
	}
	cur.cols = make([]column, len(types))
	cur.dest = make([]any, len(types))
	fields := make([]wire.Field, len(types))
	for i, t := range types {
		native := t.DatabaseTypeName()
		cur.cols[i] = column{native: native, logical: logicalFor(native)}
		cur.dest[i] = new(any)
		nullable, known := t.Nullable()
		fields[i] = wire.Field{Name: t.Name(), Logical: cur.cols[i].logical, Nullable: nullable || !known, NativeType: &cur.cols[i].native}
	}
	return cur, fields, nil
}

// drain reads a result that has no columns to its end, so the statement finishes.
func (c *cursor) drain() error {
	for c.rows.Next() {
	}
	return c.rows.Err()
}

func (c *cursor) Fetch(ctx context.Context, hint wire.FetchParams) ([][]any, bool, error) {
	deadline := time.Now().Add(time.Duration(hint.TargetMs) * time.Millisecond)
	var out [][]any
	size := 0
	for len(out) < int(hint.MaxRows) {
		if len(out) > 0 && (size >= int(hint.MaxBytes) || (hint.TargetMs > 0 && time.Now().After(deadline))) {
			return out, false, nil
		}
		if !c.rows.Next() {
			if err := c.rows.Err(); err != nil {
				return nil, false, queryError(ctx, err)
			}
			return out, true, nil
		}
		if err := c.rows.Scan(c.dest...); err != nil {
			return nil, false, queryError(ctx, err)
		}
		row := make([]any, len(c.cols))
		for i, d := range c.dest {
			v := *d.(*any)
			row[i] = encodeCell(c.cols[i], v)
			size += cellSize(v)
		}
		out = append(out, row)
	}
	return out, false, nil
}

// Close ends the read-only transaction too; rolling back a read-only one loses nothing.
func (c *cursor) Close() error {
	err := c.rows.Close()
	if c.tx != nil {
		if rerr := c.tx.Rollback(); rerr != nil && !errors.Is(rerr, sql.ErrTxDone) && err == nil {
			err = rerr
		}
	}
	return err
}

func cellSize(v any) int {
	switch x := v.(type) {
	case string:
		return len(x)
	case []byte:
		return len(x)
	case []any:
		return 8 * len(x)
	case map[string]any:
		return 16 * len(x)
	}
	return 8
}

// timestamp keeps the zone a value carries; the decoder gives offsets an unnamed location.
func timestamp(t time.Time) any {
	switch name := t.Location().String(); name {
	case "UTC":
		return wire.EncodeTimestamp(t, "utc")
	case "":
		_, offset := t.Zone()
		return wire.EncodeTimestamp(t, wire.EncodeOffset(offset))
	default:
		return wire.EncodeTimestamp(t, name)
	}
}

func encodeCell(col column, v any) any {
	if v == nil {
		return nil
	}
	switch col.logical {
	case wire.Bool:
		if b, ok := v.(bool); ok {
			return b
		}
	case wire.I64:
		if n, ok := v.(int64); ok {
			return n
		}
	case wire.F64:
		switch f := v.(type) {
		case float64:
			return wire.EncodeFloat(f)
		case float32:
			return wire.EncodeFloat(float64(f))
		}
	case wire.Decimal, wire.Str, wire.UUID, wire.JSON:
		switch x := v.(type) {
		case string:
			return x
		case time.Time:
			return x.Format("15:04:05.999999999Z07:00")
		}
		if col.logical == wire.JSON {
			if b, err := marshalJSON(v); err == nil {
				return string(b)
			}
		}
	case wire.Bytes:
		if b, ok := v.([]byte); ok {
			return wire.EncodeBytes(b)
		}
	case wire.Date:
		if t, ok := v.(time.Time); ok {
			return wire.EncodeDate(t)
		}
	case wire.Time:
		if t, ok := v.(time.Time); ok {
			h, m, s := t.Clock()
			return int64(((h*60+m)*60+s))*int64(time.Second) + int64(t.Nanosecond())
		}
	case wire.Timestamp:
		if t, ok := v.(time.Time); ok {
			if strings.HasSuffix(strings.ToLower(col.native), "with time zone") {
				return timestamp(t)
			}
			return wire.EncodeTimestamp(t, "naive")
		}
	case wire.Array:
		if list, ok := v.([]any); ok {
			return nestedList(list)
		}
	}
	return wire.Tagged("str", fmt.Sprint(v))
}

func nestedList(list []any) []any {
	out := make([]any, len(list))
	for i, v := range list {
		out[i] = nested(v)
	}
	return out
}

// nested encodes an array element, which carries no declared type, so anything but a plain scalar is tagged.
func nested(v any) any {
	switch x := v.(type) {
	case nil, bool, string, int64:
		return x
	case float64:
		if !math.IsNaN(x) && !math.IsInf(x, 0) {
			return x
		}
		return wire.Tagged("f64", wire.EncodeFloat(x))
	case time.Time:
		return wire.Tagged("timestamp", timestamp(x))
	case []byte:
		return wire.Tagged("bytes", wire.EncodeBytes(x))
	case []any:
		return wire.Tagged("array", nestedList(x))
	}
	if b, err := marshalJSON(v); err == nil {
		return wire.Tagged("json", string(b))
	}
	return fmt.Sprint(v)
}

// marshalJSON writes rows as objects in field order, or as arrays when a field has no name, as Trino's own CAST to JSON does.
func marshalJSON(v any) ([]byte, error) {
	var buf bytes.Buffer
	err := writeJSON(&buf, v)
	return buf.Bytes(), err
}

func writeJSON(buf *bytes.Buffer, v any) error {
	switch x := v.(type) {
	case trino.Row:
		named := true
		for i := range x.Len() {
			named = named && x.Name(i) != ""
		}
		open, close := byte('['), byte(']')
		if named {
			open, close = '{', '}'
		}
		buf.WriteByte(open)
		for i := range x.Len() {
			if i > 0 {
				buf.WriteByte(',')
			}
			if named {
				k, _ := json.Marshal(x.Name(i))
				buf.Write(k)
				buf.WriteByte(':')
			}
			if err := writeJSON(buf, x.Value(i)); err != nil {
				return err
			}
		}
		buf.WriteByte(close)
		return nil
	case []any:
		buf.WriteByte('[')
		for i, e := range x {
			if i > 0 {
				buf.WriteByte(',')
			}
			if err := writeJSON(buf, e); err != nil {
				return err
			}
		}
		buf.WriteByte(']')
		return nil
	case map[string]any:
		keys := make([]string, 0, len(x))
		for k := range x {
			keys = append(keys, k)
		}
		slices.Sort(keys)
		buf.WriteByte('{')
		for i, k := range keys {
			if i > 0 {
				buf.WriteByte(',')
			}
			kb, _ := json.Marshal(k)
			buf.Write(kb)
			buf.WriteByte(':')
			if err := writeJSON(buf, x[k]); err != nil {
				return err
			}
		}
		buf.WriteByte('}')
		return nil
	case float64:
		if math.IsNaN(x) || math.IsInf(x, 0) {
			v = wire.EncodeFloat(x)
		}
	}
	b, err := json.Marshal(v)
	buf.Write(b)
	return err
}
