package main

import (
	"context"
	"database/sql"
	"fmt"
	"math/big"
	"strconv"
	"strings"
	"time"

	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

type column struct {
	native  string
	logical string
}

// logicalFor maps a Snowflake type, as `FIXED` with its scale or as `NUMBER(38,2)` with scale -1, onto the parent's logical types.
func logicalFor(native string, scale int64) string {
	t := strings.ToUpper(native)
	base := t
	if i := strings.IndexAny(t, "( "); i >= 0 {
		base = t[:i]
		if scale < 0 {
			if _, s, ok := strings.Cut(strings.TrimSuffix(t[i+1:], ")"), ","); ok {
				scale, _ = strconv.ParseInt(strings.TrimSpace(s), 10, 64)
			} else {
				scale = 0
			}
		}
	}
	switch base {
	case "FIXED", "NUMBER", "DECIMAL", "NUMERIC":
		if scale == 0 {
			return wire.I64
		}
		return wire.Decimal
	case "INT", "INTEGER", "BIGINT", "SMALLINT", "TINYINT", "BYTEINT":
		return wire.I64
	case "REAL", "FLOAT", "FLOAT4", "FLOAT8", "DOUBLE":
		return wire.F64
	case "DECFLOAT":
		return wire.Decimal
	case "BOOLEAN":
		return wire.Bool
	case "BINARY", "VARBINARY":
		return wire.Bytes
	case "DATE":
		return wire.Date
	case "TIME":
		return wire.Time
	case "TIMESTAMP_NTZ", "TIMESTAMP_LTZ", "TIMESTAMP_TZ", "DATETIME", "TIMESTAMP":
		return wire.Timestamp
	case "VARIANT", "OBJECT", "ARRAY", "MAP":
		return wire.JSON
	}
	return wire.Str
}

type cursor struct {
	rows *sql.Rows
	cols []column
	dest []any
}

func newCursor(rows *sql.Rows) (*cursor, []wire.Field, error) {
	cur := &cursor{rows: rows}
	types, err := rows.ColumnTypes()
	if err != nil {
		return cur, nil, err
	}
	cur.cols = make([]column, len(types))
	cur.dest = make([]any, len(types))
	fields := make([]wire.Field, len(types))
	for i, t := range types {
		native := t.DatabaseTypeName()
		_, scale, _ := t.DecimalSize()
		cur.cols[i] = column{native: native, logical: logicalFor(native, scale)}
		cur.dest[i] = new(any)
		nullable, known := t.Nullable()
		fields[i] = wire.Field{Name: t.Name(), Logical: cur.cols[i].logical, Nullable: nullable || !known, NativeType: &cur.cols[i].native}
	}
	return cur, fields, nil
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

func (c *cursor) Close() error {
	return c.rows.Close()
}

func cellSize(v any) int {
	switch x := v.(type) {
	case string:
		return len(x)
	case []byte:
		return len(x)
	}
	return 8
}

// timestamp keeps the zone a value carries; an offset-only zone has no name.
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

// encodeCell takes what the driver hands back, which is text for most numbers, and encodes it for its column.
func encodeCell(col column, v any) any {
	if v == nil {
		return nil
	}
	switch col.logical {
	case wire.Bool:
		switch x := v.(type) {
		case bool:
			return x
		case string:
			if b, err := strconv.ParseBool(x); err == nil {
				return b
			}
		}
	case wire.I64:
		switch x := v.(type) {
		case int64:
			return x
		case string:
			if n, err := strconv.ParseInt(x, 10, 64); err == nil {
				return n
			}
			// Past int64 it stays exact as text.
			return wire.Tagged("str", x)
		}
	case wire.F64:
		switch x := v.(type) {
		case float64:
			return wire.EncodeFloat(x)
		case string:
			if f, err := strconv.ParseFloat(x, 64); err == nil {
				return wire.EncodeFloat(f)
			}
		}
	case wire.Decimal:
		switch x := v.(type) {
		case string:
			return x
		case float64:
			return strconv.FormatFloat(x, 'f', -1, 64)
		case *big.Float:
			return x.Text('f', -1)
		case big.Float:
			return x.Text('f', -1)
		case int64:
			return strconv.FormatInt(x, 10)
		}
	case wire.Str, wire.JSON:
		if s, ok := v.(string); ok {
			return s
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
			if strings.EqualFold(col.native, "TIMESTAMP_NTZ") {
				return wire.EncodeTimestamp(t, "naive")
			}
			return timestamp(t)
		}
	}
	return wire.Tagged("str", fmt.Sprint(v))
}
