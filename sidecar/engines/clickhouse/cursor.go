package main

import (
	"context"
	"encoding/json"
	"fmt"
	"math"
	"math/big"
	"reflect"
	"strconv"
	"strings"
	"time"

	"github.com/ClickHouse/clickhouse-go/v2/lib/driver"

	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

type column struct {
	native  string
	logical string
	// Digits after the point for a Decimal; the scanned value drops trailing zeros.
	scale int32
}

// unwrap strips the wrappers that do not change how a value reads.
func unwrap(native string) (inner string, nullable bool) {
	t := native
	if s, ok := strings.CutPrefix(t, "LowCardinality("); ok {
		t = strings.TrimSuffix(s, ")")
	}
	if s, ok := strings.CutPrefix(t, "Nullable("); ok {
		return strings.TrimSuffix(s, ")"), true
	}
	return t, false
}

// logicalFor maps a ClickHouse type name onto the parent's logical types.
func logicalFor(native string) string {
	t, _ := unwrap(native)
	switch t {
	case "Bool":
		return wire.Bool
	case "Int8", "Int16", "Int32", "Int64", "UInt8", "UInt16", "UInt32":
		return wire.I64
	case "UInt64":
		return wire.U64
	case "Int128", "Int256", "UInt128", "UInt256":
		return wire.Decimal
	case "Float32", "Float64", "BFloat16":
		return wire.F64
	case "String", "IPv4", "IPv6":
		return wire.Str
	case "UUID":
		return wire.UUID
	case "Date", "Date32":
		return wire.Date
	}
	for _, p := range [...]struct{ prefix, logical string }{
		{"Decimal", wire.Decimal},
		{"FixedString", wire.Str},
		{"Enum", wire.Str},
		{"DateTime", wire.Timestamp},
		{"Array(", wire.Array},
		{"Map(", wire.JSON},
		{"Tuple(", wire.JSON},
		{"Nested(", wire.JSON},
		{"JSON", wire.JSON},
		{"Variant(", wire.JSON},
		{"Dynamic", wire.JSON},
	} {
		if strings.HasPrefix(t, p.prefix) {
			return p.logical
		}
	}
	return wire.Str
}

// decimalScale reads S from Decimal(P, S) or DecimalN(S).
func decimalScale(native string) int32 {
	t, _ := unwrap(native)
	open, end := strings.IndexByte(t, '('), strings.LastIndexByte(t, ')')
	if !strings.HasPrefix(t, "Decimal") || open < 0 || end < open {
		return 0
	}
	args := strings.Split(t[open+1:end], ",")
	n, err := strconv.ParseInt(strings.TrimSpace(args[len(args)-1]), 10, 32)
	if err != nil {
		return 0
	}
	return int32(n)
}

type cursor struct {
	rows driver.Rows
	cols []column
	dest []any
}

func newCursor(rows driver.Rows) (*cursor, []wire.Field) {
	types := rows.ColumnTypes()
	cols := make([]column, len(types))
	dest := make([]any, len(types))
	fields := make([]wire.Field, len(types))
	for i, t := range types {
		native := t.DatabaseTypeName()
		_, nullable := unwrap(native)
		cols[i] = column{native: native, logical: logicalFor(native), scale: decimalScale(native)}
		dest[i] = reflect.New(t.ScanType()).Interface()
		fields[i] = wire.Field{Name: t.Name(), Logical: cols[i].logical, Nullable: nullable, NativeType: &cols[i].native}
	}
	return &cursor{rows: rows, cols: cols, dest: dest}, fields
}

func (c *cursor) Fetch(ctx context.Context, hint wire.FetchParams) ([][]any, bool, error) {
	deadline := time.Now().Add(time.Duration(hint.TargetMs) * time.Millisecond)
	var out [][]any
	bytes := 0
	for len(out) < int(hint.MaxRows) {
		if len(out) > 0 && (bytes >= int(hint.MaxBytes) || (hint.TargetMs > 0 && time.Now().After(deadline))) {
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
			v := deref(reflect.ValueOf(d).Elem().Interface())
			row[i] = encodeCell(c.cols[i], v)
			bytes += cellSize(v)
		}
		out = append(out, row)
	}
	return out, false, nil
}

func (c *cursor) Close() error { return c.rows.Close() }

var bigInt = reflect.TypeOf((*big.Int)(nil))

// deref turns a Nullable column's pointer into its value, or nil; *big.Int stays a pointer, its methods need one.
func deref(v any) any {
	rv := reflect.ValueOf(v)
	for rv.Kind() == reflect.Pointer {
		if rv.IsNil() {
			return nil
		}
		if rv.Type() == bigInt {
			return rv.Interface()
		}
		rv = rv.Elem()
	}
	if !rv.IsValid() {
		return nil
	}
	return rv.Interface()
}

func cellSize(v any) int {
	switch x := v.(type) {
	case string:
		return len(x)
	case []byte:
		return len(x)
	}
	if rv := reflect.ValueOf(v); rv.Kind() == reflect.Slice || rv.Kind() == reflect.Map {
		return 8 * rv.Len()
	}
	return 8
}

// timestamp keeps a named zone and reads everything else as UTC.
func timestamp(t time.Time) any {
	switch name := t.Location().String(); name {
	case "", "UTC", "Local":
		return wire.EncodeTimestamp(t.UTC(), "utc")
	default:
		return wire.EncodeTimestamp(t, name)
	}
}

func encodeCell(col column, v any) any {
	if v == nil {
		return nil
	}
	rv := reflect.ValueOf(v)
	switch col.logical {
	case wire.Bool:
		if b, ok := v.(bool); ok {
			return b
		}
	case wire.I64:
		switch rv.Kind() {
		case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
			return rv.Int()
		case reflect.Uint8, reflect.Uint16, reflect.Uint32:
			return int64(rv.Uint())
		}
	case wire.U64:
		if n, ok := v.(uint64); ok {
			return n
		}
	case wire.F64:
		switch rv.Kind() {
		case reflect.Float32, reflect.Float64:
			return wire.EncodeFloat(rv.Float())
		}
	case wire.Decimal:
		if d, ok := v.(interface{ StringFixed(int32) string }); ok {
			return d.StringFixed(col.scale)
		}
		if s, ok := v.(fmt.Stringer); ok {
			return s.String()
		}
	case wire.Str:
		switch x := v.(type) {
		case string:
			return x
		case fmt.Stringer:
			return x.String()
		}
	case wire.UUID:
		if s, ok := v.(fmt.Stringer); ok {
			return s.String()
		}
	case wire.Date:
		if t, ok := v.(time.Time); ok {
			return wire.EncodeDate(t)
		}
	case wire.Timestamp:
		if t, ok := v.(time.Time); ok {
			return timestamp(t)
		}
	case wire.Array:
		if rv.Kind() == reflect.Slice {
			return nestedList(rv)
		}
	case wire.JSON:
		if b, err := json.Marshal(v); err == nil {
			return string(b)
		}
	}
	return wire.Tagged("str", fmt.Sprint(v))
}

func nestedList(rv reflect.Value) []any {
	out := make([]any, rv.Len())
	for i := range out {
		out[i] = nested(deref(rv.Index(i).Interface()))
	}
	return out
}

// nested encodes an array element, which carries no declared type, so anything but a plain scalar is tagged.
func nested(v any) any {
	if v == nil {
		return nil
	}
	rv := reflect.ValueOf(v)
	switch x := v.(type) {
	case bool, string:
		return x
	case time.Time:
		return wire.Tagged("timestamp", timestamp(x))
	case []byte:
		return wire.Tagged("bytes", wire.EncodeBytes(x))
	case fmt.Stringer:
		return x.String()
	}
	switch rv.Kind() {
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		return rv.Int()
	case reflect.Uint8, reflect.Uint16, reflect.Uint32, reflect.Uint64:
		return rv.Uint()
	case reflect.Float32, reflect.Float64:
		if f := rv.Float(); !math.IsNaN(f) && !math.IsInf(f, 0) {
			return f
		}
		return wire.Tagged("f64", wire.EncodeFloat(rv.Float()))
	case reflect.Slice, reflect.Array:
		return wire.Tagged("array", nestedList(rv))
	}
	return fmt.Sprint(v)
}
