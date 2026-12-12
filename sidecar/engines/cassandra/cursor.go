package main

import (
	"context"
	"encoding/binary"
	"fmt"
	"math"
	"math/big"
	"net"
	"reflect"
	"sort"
	"strings"
	"time"

	gocql "github.com/apache/cassandra-gocql-driver/v2"
	"gopkg.in/inf.v0"

	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

// cell keeps a value's raw bytes so a null stays distinct from a zero until it is encoded.
type cell struct {
	info gocql.TypeInfo
	data []byte
}

func (c *cell) UnmarshalCQL(info gocql.TypeInfo, data []byte) error {
	c.info = info
	if data == nil {
		c.data = nil
		return nil
	}
	c.data = append(c.data[:0:0], data...)
	return nil
}

type column struct {
	name    string
	info    gocql.TypeInfo
	native  string
	logical string
	// A tuple scans into one cell per element.
	width int
}

// The cursor reads one server page at a time, so a page is fetched only when the parent asks for rows.
type cursor struct {
	session  *gocql.Session
	text     string
	args     []any
	pageRows int
	iter     *gocql.Iter
	cols     []column
	cells    []any
	// start is the paging state that produced the current page; nil for the first.
	start []byte
	next  []byte
	read  int
	rows  int
	done  bool
}

func (c *cursor) page(ctx context.Context, state []byte) error {
	if c.iter != nil {
		if err := c.iter.Close(); err != nil {
			return queryError(ctx, err)
		}
	}
	q := c.session.Query(c.text, c.args...).WithContext(ctx).PageSize(c.pageRows).PageState(state)
	c.iter = q.Iter()
	c.start, c.read, c.rows = state, 0, c.iter.NumRows()
	c.next = append([]byte(nil), c.iter.PageState()...)
	if c.rows == 0 {
		if err := c.iter.Close(); err != nil {
			return queryError(ctx, err)
		}
	}
	if c.cols == nil {
		c.describe(c.iter.Columns())
	}
	return nil
}

func (c *cursor) describe(infos []gocql.ColumnInfo) {
	c.cols = make([]column, 0, len(infos))
	for _, ci := range infos {
		width := 1
		if t, ok := ci.TypeInfo.(gocql.TupleTypeInfo); ok {
			width = len(t.Elems)
		}
		native := typeName(ci.TypeInfo)
		c.cols = append(c.cols, column{name: ci.Name, info: ci.TypeInfo, native: native, logical: logicalFor(native), width: width})
		for range width {
			c.cells = append(c.cells, &cell{})
		}
	}
}

func (c *cursor) fields() []wire.Field {
	out := make([]wire.Field, len(c.cols))
	for i := range c.cols {
		out[i] = wire.Field{Name: c.cols[i].name, Logical: c.cols[i].logical, Nullable: true, NativeType: &c.cols[i].native}
	}
	return out
}

// advance moves to the next page that has rows; false means the result is exhausted.
func (c *cursor) advance(ctx context.Context) (bool, error) {
	for c.read >= c.rows {
		if c.done || len(c.next) == 0 {
			c.done = true
			return false, nil
		}
		if err := c.page(ctx, c.next); err != nil {
			return false, err
		}
	}
	return true, nil
}

func (c *cursor) skip(ctx context.Context, n int) error {
	for ; n > 0; n-- {
		more, err := c.advance(ctx)
		if err != nil || !more {
			return err
		}
		if !c.iter.Scan(c.cells...) {
			return queryError(ctx, c.iter.Close())
		}
		c.read++
	}
	return nil
}

func (c *cursor) Fetch(ctx context.Context, hint wire.FetchParams) ([][]any, bool, error) {
	deadline := time.Now().Add(time.Duration(hint.TargetMs) * time.Millisecond)
	var out [][]any
	bytes := 0
	for len(out) < int(hint.MaxRows) {
		if len(out) > 0 && (bytes >= int(hint.MaxBytes) || (hint.TargetMs > 0 && time.Now().After(deadline))) {
			return out, false, nil
		}
		// Fetching the next page is left to the next call, so this one never blocks on a page it may not need.
		if len(out) > 0 && c.read >= c.rows {
			return out, false, nil
		}
		more, err := c.advance(ctx)
		if err != nil {
			return nil, false, err
		}
		if !more {
			return out, true, nil
		}
		if !c.iter.Scan(c.cells...) {
			return nil, false, queryError(ctx, c.iter.Close())
		}
		c.read++
		row, n, err := c.row()
		if err != nil {
			return nil, false, wire.Errorf(wire.KindQuery, "%v", err)
		}
		out = append(out, row)
		bytes += n
		// Saying done with the last row keeps a resume token from ever pointing past the end.
		if c.read >= c.rows && len(c.next) == 0 {
			c.done = true
			return out, true, nil
		}
	}
	return out, false, nil
}

func (c *cursor) row() ([]any, int, error) {
	row := make([]any, len(c.cols))
	at, size := 0, 0
	for i, col := range c.cols {
		cells := c.cells[at : at+col.width]
		at += col.width
		for _, x := range cells {
			size += len(x.(*cell).data) + 8
		}
		v, err := encodeColumn(col, cells)
		if err != nil {
			return nil, 0, fmt.Errorf("column %s: %w", col.name, err)
		}
		row[i] = v
	}
	return row, size, nil
}

// Resume packs the page size, the rows already read from the current page and that page's paging state.
func (c *cursor) Resume() []byte {
	start, skip := c.start, c.read
	if c.read >= c.rows {
		start, skip = c.next, 0
	}
	out := binary.BigEndian.AppendUint32(nil, uint32(c.pageRows))
	out = binary.BigEndian.AppendUint32(out, uint32(skip))
	return append(out, start...)
}

func decodeResume(b []byte) (pageRows, skip int, state []byte, err error) {
	if len(b) < 8 {
		return 0, 0, nil, wire.Errorf(wire.KindQuery, "the resume token is malformed")
	}
	pageRows, skip = int(binary.BigEndian.Uint32(b)), int(binary.BigEndian.Uint32(b[4:]))
	if pageRows <= 0 {
		return 0, 0, nil, wire.Errorf(wire.KindQuery, "the resume token is malformed")
	}
	if len(b) > 8 {
		state = b[8:]
	}
	return pageRows, skip, state, nil
}

func (c *cursor) Close() error {
	if c.iter == nil {
		return nil
	}
	return c.iter.Close()
}

var simpleNames = map[gocql.Type]string{
	gocql.TypeAscii:     "ascii",
	gocql.TypeBigInt:    "bigint",
	gocql.TypeBlob:      "blob",
	gocql.TypeBoolean:   "boolean",
	gocql.TypeCounter:   "counter",
	gocql.TypeDecimal:   "decimal",
	gocql.TypeDouble:    "double",
	gocql.TypeFloat:     "float",
	gocql.TypeInt:       "int",
	gocql.TypeText:      "text",
	gocql.TypeTimestamp: "timestamp",
	gocql.TypeUUID:      "uuid",
	gocql.TypeVarchar:   "text",
	gocql.TypeVarint:    "varint",
	gocql.TypeTimeUUID:  "timeuuid",
	gocql.TypeInet:      "inet",
	gocql.TypeDate:      "date",
	gocql.TypeTime:      "time",
	gocql.TypeSmallInt:  "smallint",
	gocql.TypeTinyInt:   "tinyint",
	gocql.TypeDuration:  "duration",
}

// typeName spells a type the way CQL and system_schema do.
func typeName(info gocql.TypeInfo) string {
	switch t := info.(type) {
	case gocql.CollectionType:
		switch t.Type() {
		case gocql.TypeMap:
			return "map<" + typeName(t.Key) + ", " + typeName(t.Elem) + ">"
		case gocql.TypeSet:
			return "set<" + typeName(t.Elem) + ">"
		}
		return "list<" + typeName(t.Elem) + ">"
	case gocql.TupleTypeInfo:
		elems := make([]string, len(t.Elems))
		for i, e := range t.Elems {
			elems[i] = typeName(e)
		}
		return "tuple<" + strings.Join(elems, ", ") + ">"
	case gocql.UDTTypeInfo:
		return t.Name
	case gocql.VectorType:
		return fmt.Sprintf("vector<%s, %d>", typeName(t.SubType), t.Dimensions)
	}
	if name, ok := simpleNames[info.Type()]; ok {
		return name
	}
	return "custom"
}

// logicalFor maps a CQL type name, as typeName or system_schema spells it, onto the parent's logical types.
func logicalFor(native string) string {
	t := strings.TrimSpace(native)
	for {
		inner, ok := strings.CutPrefix(t, "frozen<")
		if !ok {
			break
		}
		t = strings.TrimSuffix(inner, ">")
	}
	switch t {
	case "ascii", "text", "varchar", "inet":
		return wire.Str
	case "bigint", "counter", "int", "smallint", "tinyint":
		return wire.I64
	case "varint", "decimal":
		return wire.Decimal
	case "float", "double":
		return wire.F64
	case "boolean":
		return wire.Bool
	case "blob":
		return wire.Bytes
	case "uuid", "timeuuid":
		return wire.UUID
	case "timestamp":
		return wire.Timestamp
	case "date":
		return wire.Date
	case "time":
		return wire.Time
	case "duration":
		return wire.Interval
	case "custom":
		return wire.Str
	}
	switch {
	case strings.HasPrefix(t, "list<"), strings.HasPrefix(t, "set<"), strings.HasPrefix(t, "tuple<"):
		return wire.Array
	case strings.HasPrefix(t, "map<"):
		return wire.Document
	case strings.HasPrefix(t, "vector<float,"):
		return wire.Vector
	case strings.HasPrefix(t, "vector<"):
		return wire.Array
	case strings.HasPrefix(t, "'"):
		return wire.Str
	}
	// Anything else is a user-defined type, which reads as named fields.
	return wire.Document
}

// udtValue holds a user-defined type's fields in declaration order, nulls kept.
type udtValue []any

func decode(info gocql.TypeInfo, data []byte) (any, error) {
	if data == nil {
		return nil, nil
	}
	if t, ok := info.(gocql.UDTTypeInfo); ok {
		return decodeUDT(t, data)
	}
	zero := info.Zero()
	if zero == nil {
		return data, nil
	}
	ptr := reflect.New(reflect.TypeOf(zero))
	if err := gocql.Unmarshal(info, data, ptr.Interface()); err != nil {
		return nil, err
	}
	return ptr.Elem().Interface(), nil
}

// The driver reads a null UDT field as its zero value, so the fields are split here: each is an int32 length, -1 for null.
func decodeUDT(t gocql.UDTTypeInfo, data []byte) (udtValue, error) {
	out := make(udtValue, len(t.Elements))
	for i, f := range t.Elements {
		// Fields added after the value was written are absent, which reads as null.
		if len(data) < 4 {
			break
		}
		n := int32(binary.BigEndian.Uint32(data))
		data = data[4:]
		if n < 0 {
			continue
		}
		if int(n) > len(data) {
			return nil, fmt.Errorf("field %s overruns the value", f.Name)
		}
		v, err := decode(f.Type, data[:n])
		if err != nil {
			return nil, err
		}
		out[i], data = v, data[n:]
	}
	return out, nil
}

func encodeColumn(col column, cells []any) (any, error) {
	if tuple, ok := col.info.(gocql.TupleTypeInfo); ok {
		out := make([]any, len(tuple.Elems))
		null := true
		for i, x := range cells {
			c := x.(*cell)
			v, err := decode(tuple.Elems[i], c.data)
			if err != nil {
				return nil, err
			}
			null = null && v == nil
			out[i] = nested(tuple.Elems[i], v)
		}
		// A null tuple and a tuple of nulls arrive the same way.
		if null {
			return nil, nil
		}
		return out, nil
	}
	c := cells[0].(*cell)
	v, err := decode(col.info, c.data)
	if err != nil || v == nil {
		return nil, err
	}
	return encodeCell(col, v), nil
}

func encodeCell(col column, v any) any {
	rv := reflect.ValueOf(v)
	switch col.logical {
	case wire.Str:
		switch x := v.(type) {
		case string:
			return x
		case net.IP:
			return x.String()
		}
	case wire.I64:
		switch rv.Kind() {
		case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
			return rv.Int()
		}
	case wire.Decimal:
		switch x := v.(type) {
		case *big.Int:
			return x.String()
		case *inf.Dec:
			return x.String()
		}
	case wire.F64:
		switch rv.Kind() {
		case reflect.Float32, reflect.Float64:
			return wire.EncodeFloat(rv.Float())
		}
	case wire.Bool:
		if b, ok := v.(bool); ok {
			return b
		}
	case wire.Bytes:
		if b, ok := v.([]byte); ok {
			return wire.EncodeBytes(b)
		}
	case wire.UUID:
		if u, ok := v.(gocql.UUID); ok {
			return u.String()
		}
	case wire.Timestamp:
		if t, ok := v.(time.Time); ok {
			return wire.EncodeTimestamp(t.UTC(), "utc")
		}
	case wire.Date:
		if t, ok := v.(time.Time); ok {
			return wire.EncodeDate(t)
		}
	case wire.Time:
		if d, ok := v.(time.Duration); ok {
			return d.Nanoseconds()
		}
	case wire.Interval:
		if d, ok := v.(gocql.Duration); ok {
			return []any{d.Months, d.Days, d.Nanoseconds}
		}
	case wire.Vector:
		if rv.Kind() == reflect.Slice {
			out := make([]any, rv.Len())
			for i := range out {
				out[i] = rv.Index(i).Float()
			}
			return out
		}
	case wire.Array:
		if list := elements(col.info, v); list != nil {
			return list
		}
	case wire.Document:
		if doc := document(col.info, v); doc != nil {
			return doc
		}
	}
	return wire.Tagged("str", fmt.Sprint(v))
}

// elements encodes a list, set or vector; it is nil for anything else.
func elements(info gocql.TypeInfo, v any) []any {
	var elem gocql.TypeInfo
	switch t := info.(type) {
	case gocql.CollectionType:
		elem = t.Elem
	case gocql.VectorType:
		elem = t.SubType
	default:
		return nil
	}
	rv := reflect.ValueOf(v)
	if rv.Kind() != reflect.Slice {
		return nil
	}
	out := make([]any, rv.Len())
	for i := range out {
		out[i] = nested(elem, rv.Index(i).Interface())
	}
	return out
}

// document encodes a map or a user-defined type as ordered [key, value] pairs; it is nil for anything else.
func document(info gocql.TypeInfo, v any) []any {
	switch t := info.(type) {
	case gocql.UDTTypeInfo:
		out := make([]any, 0, len(t.Elements))
		switch fields := v.(type) {
		case udtValue:
			for i, f := range t.Elements {
				out = append(out, []any{f.Name, nested(f.Type, fields[i])})
			}
		// Inside a collection the driver decodes the UDT itself, with null fields as zero values.
		case map[string]any:
			for _, f := range t.Elements {
				out = append(out, []any{f.Name, nested(f.Type, fields[f.Name])})
			}
		default:
			return nil
		}
		return out
	case gocql.CollectionType:
		rv := reflect.ValueOf(v)
		if t.Type() != gocql.TypeMap || rv.Kind() != reflect.Map {
			return nil
		}
		keys := rv.MapKeys()
		sort.Slice(keys, func(i, j int) bool { return less(keys[i].Interface(), keys[j].Interface()) })
		out := make([]any, 0, len(keys))
		for _, k := range keys {
			out = append(out, []any{keyText(k.Interface()), nested(t.Elem, rv.MapIndex(k).Interface())})
		}
		return out
	}
	return nil
}

// less orders map keys the way the server stores them for the common key types.
func less(a, b any) bool {
	ra, rb := reflect.ValueOf(a), reflect.ValueOf(b)
	switch ra.Kind() {
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		return ra.Int() < rb.Int()
	case reflect.Float32, reflect.Float64:
		return ra.Float() < rb.Float()
	}
	if ta, ok := a.(time.Time); ok {
		return ta.Before(b.(time.Time))
	}
	return keyText(a) < keyText(b)
}

func keyText(k any) string {
	switch x := k.(type) {
	case string:
		return x
	case time.Time:
		return x.UTC().Format(time.RFC3339Nano)
	case []byte:
		return wire.EncodeBytes(x)
	}
	return fmt.Sprint(k)
}

// nested encodes a value inside a collection, tuple or UDT, which carries no declared type, so it is tagged unless plain.
func nested(info gocql.TypeInfo, v any) any {
	if v == nil {
		return nil
	}
	rv := reflect.ValueOf(v)
	if rv.Kind() == reflect.Pointer && rv.IsNil() {
		return nil
	}
	native := typeName(info)
	switch x := v.(type) {
	case bool, string:
		return x
	case net.IP:
		return x.String()
	case *big.Int, *inf.Dec:
		return wire.Tagged("decimal", fmt.Sprint(x))
	case []byte:
		return wire.Tagged("bytes", wire.EncodeBytes(x))
	case gocql.UUID:
		return wire.Tagged("uuid", x.String())
	case time.Time:
		if native == "date" {
			return wire.Tagged("date", wire.EncodeDate(x))
		}
		return wire.Tagged("timestamp", wire.EncodeTimestamp(x.UTC(), "utc"))
	case time.Duration:
		return wire.Tagged("time", x.Nanoseconds())
	case gocql.Duration:
		return wire.Tagged("interval", []any{x.Months, x.Days, x.Nanoseconds})
	}
	switch rv.Kind() {
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		return rv.Int()
	case reflect.Float32, reflect.Float64:
		if f := rv.Float(); !math.IsNaN(f) && !math.IsInf(f, 0) {
			return f
		}
		return wire.Tagged("f64", wire.EncodeFloat(rv.Float()))
	}
	if list := elements(info, v); list != nil {
		return wire.Tagged("array", list)
	}
	if doc := document(info, v); doc != nil {
		return wire.Tagged("document", doc)
	}
	if t, ok := info.(gocql.TupleTypeInfo); ok && rv.Kind() == reflect.Slice {
		out := make([]any, rv.Len())
		for i := range out {
			out[i] = nested(t.Elems[min(i, len(t.Elems)-1)], rv.Index(i).Interface())
		}
		return wire.Tagged("array", out)
	}
	return fmt.Sprint(v)
}
