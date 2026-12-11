package main

import (
	"context"
	"fmt"
	"math"
	"slices"
	"time"

	"github.com/neo4j/neo4j-go-driver/v5/neo4j"
	"github.com/neo4j/neo4j-go-driver/v5/neo4j/dbtype"

	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

// graphShaped is true when every value in the first record is a node, a relationship or a path.
func graphShaped(values []any) bool {
	for _, v := range values {
		switch v.(type) {
		case dbtype.Node, dbtype.Relationship, dbtype.Path:
		default:
			return false
		}
	}
	return len(values) > 0
}

// graphState remembers which elements went out, so each node and edge appears once per result.
type graphState struct {
	nodes, edges map[string]bool
	// Elements of a record that did not fit in the last batch.
	pending [][]any
}

func (g *graphState) add(v any) error {
	switch x := v.(type) {
	case nil:
	case dbtype.Node:
		if !g.nodes[x.ElementId] {
			g.nodes[x.ElementId] = true
			g.pending = append(g.pending, []any{"node", nested(x)})
		}
	case dbtype.Relationship:
		if !g.edges[x.ElementId] {
			g.edges[x.ElementId] = true
			g.pending = append(g.pending, []any{"edge", nested(x)})
		}
	case dbtype.Path:
		for _, n := range x.Nodes {
			_ = g.add(n)
		}
		for _, r := range x.Relationships {
			_ = g.add(r)
		}
	default:
		return wire.Errorf(wire.KindQuery, "a graph result returned a %T; return graph elements and values in separate queries", v)
	}
	return nil
}

type cursor struct {
	session neo4j.SessionWithContext
	result  neo4j.ResultWithContext
	// Declared column types for a table; nil for a graph.
	types []string
	graph *graphState
	// The driver errors on a read past the end, and the server asks once more after done.
	done bool
}

func (c *cursor) Fetch(ctx context.Context, hint wire.FetchParams) ([][]any, bool, error) {
	deadline := time.Now().Add(time.Duration(hint.TargetMs) * time.Millisecond)
	var out [][]any
	size := 0
	for !c.done && len(out) < int(hint.MaxRows) {
		if c.graph != nil && len(c.graph.pending) > 0 {
			out = append(out, c.graph.pending[0])
			c.graph.pending = c.graph.pending[1:]
			continue
		}
		if len(out) > 0 && (size >= int(hint.MaxBytes) || (hint.TargetMs > 0 && time.Now().After(deadline))) {
			return out, false, nil
		}
		var rec *neo4j.Record
		if !c.result.NextRecord(ctx, &rec) {
			if err := c.result.Err(); err != nil {
				return nil, false, queryError(ctx, err)
			}
			c.done = true
			return out, true, nil
		}
		for _, v := range rec.Values {
			size += valueSize(v)
		}
		if c.graph != nil {
			for _, v := range rec.Values {
				if err := c.graph.add(v); err != nil {
					return nil, false, err
				}
			}
			continue
		}
		row := make([]any, len(rec.Values))
		for i, v := range rec.Values {
			row[i] = cell(c.types[i], v)
		}
		out = append(out, row)
	}
	return out, c.done, nil
}

func (c *cursor) Close() error {
	return c.session.Close(context.Background())
}

func valueSize(v any) int {
	switch x := v.(type) {
	case string:
		return len(x)
	case []byte:
		return len(x)
	case []any:
		n := 8
		for _, e := range x {
			n += valueSize(e)
		}
		return n
	case map[string]any:
		n := 16
		for k, e := range x {
			n += len(k) + valueSize(e)
		}
		return n
	case dbtype.Node:
		return 32 + valueSize(x.Props)
	case dbtype.Relationship:
		return 48 + valueSize(x.Props)
	case dbtype.Path:
		n := 0
		for _, e := range x.Nodes {
			n += valueSize(e)
		}
		for _, e := range x.Relationships {
			n += valueSize(e)
		}
		return n
	}
	return 8
}

// logicalOf is the logical type a value carries; a column declares its first row's.
func logicalOf(v any) string {
	switch v.(type) {
	case bool:
		return wire.Bool
	case int64:
		return wire.I64
	case float64:
		return wire.F64
	case string:
		return wire.Str
	case []byte:
		return wire.Bytes
	case dbtype.Date:
		return wire.Date
	case dbtype.LocalTime:
		return wire.Time
	case dbtype.LocalDateTime, time.Time:
		return wire.Timestamp
	case dbtype.Duration:
		if _, ok := interval(v.(dbtype.Duration)); ok {
			return wire.Interval
		}
	case []any:
		return wire.Array
	case map[string]any, dbtype.Node, dbtype.Relationship, dbtype.Path, dbtype.Point2D, dbtype.Point3D:
		return wire.Document
	}
	return wire.Str
}

var tags = map[string]string{
	wire.Bool: "bool", wire.I64: "i64", wire.F64: "f64", wire.Str: "str", wire.Bytes: "bytes",
	wire.Date: "date", wire.Time: "time", wire.Timestamp: "timestamp", wire.Interval: "interval",
	wire.Array: "array", wire.Document: "document",
}

// cell writes a table cell untagged when it has its column's type, and tagged otherwise.
func cell(declared string, v any) any {
	if v == nil {
		return nil
	}
	logical := logicalOf(v)
	if logical == declared {
		return body(v)
	}
	return wire.Tagged(tags[logical], body(v))
}

// nested is the self-describing form: plain JSON scalars stay plain, everything else is tagged.
func nested(v any) any {
	switch x := v.(type) {
	case nil, bool, string, int64:
		return x
	case float64:
		if !math.IsNaN(x) && !math.IsInf(x, 0) {
			return x
		}
	}
	return wire.Tagged(tags[logicalOf(v)], body(v))
}

func interval(d dbtype.Duration) ([3]int64, bool) {
	nanos := d.Seconds*int64(time.Second) + int64(d.Nanos)
	fits := d.Months >= math.MinInt32 && d.Months <= math.MaxInt32 && d.Days >= math.MinInt32 && d.Days <= math.MaxInt32 &&
		d.Seconds > math.MinInt64/int64(time.Second) && d.Seconds < math.MaxInt64/int64(time.Second)
	return [3]int64{d.Months, d.Days, nanos}, fits
}

func timestamp(t time.Time) any {
	switch name := t.Location().String(); name {
	case "UTC":
		return wire.EncodeTimestamp(t, "utc")
	case "", "Offset":
		_, offset := t.Zone()
		return wire.EncodeTimestamp(t, wire.EncodeOffset(offset))
	default:
		return wire.EncodeTimestamp(t, name)
	}
}

type pair = [2]any

func document(fields ...pair) [][2]any { return fields }

func props(m map[string]any) [][2]any {
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	slices.Sort(keys)
	out := make([][2]any, len(keys))
	for i, k := range keys {
		out[i] = pair{k, nested(m[k])}
	}
	return out
}

func list(items []any) []any {
	out := make([]any, len(items))
	for i, v := range items {
		out[i] = nested(v)
	}
	return out
}

func node(n dbtype.Node) [][2]any {
	labels := make([]any, len(n.Labels))
	for i, l := range n.Labels {
		labels[i] = l
	}
	return document(
		pair{"elementId", n.ElementId},
		pair{"labels", wire.Tagged("array", labels)},
		pair{"properties", wire.Tagged("document", props(n.Props))},
	)
}

func relationship(r dbtype.Relationship) [][2]any {
	return document(
		pair{"elementId", r.ElementId},
		pair{"type", r.Type},
		pair{"startElementId", r.StartElementId},
		pair{"endElementId", r.EndElementId},
		pair{"properties", wire.Tagged("document", props(r.Props))},
	)
}

// body is the untagged wire form of a value of logicalOf(v).
func body(v any) any {
	switch x := v.(type) {
	case bool, string, int64:
		return x
	case float64:
		return wire.EncodeFloat(x)
	case []byte:
		return wire.EncodeBytes(x)
	case dbtype.Date:
		return wire.EncodeDate(time.Time(x))
	case dbtype.LocalTime:
		h, m, s := time.Time(x).Clock()
		return int64((h*60+m)*60+s)*int64(time.Second) + int64(time.Time(x).Nanosecond())
	case dbtype.LocalDateTime:
		return wire.EncodeTimestamp(time.Time(x), "naive")
	case time.Time:
		return timestamp(x)
	case dbtype.Duration:
		if parts, ok := interval(x); ok {
			return parts
		}
		return x.String()
	case []any:
		return list(x)
	case map[string]any:
		return props(x)
	case dbtype.Node:
		return node(x)
	case dbtype.Relationship:
		return relationship(x)
	case dbtype.Path:
		nodes := make([]any, len(x.Nodes))
		for i, n := range x.Nodes {
			nodes[i] = nested(n)
		}
		rels := make([]any, len(x.Relationships))
		for i, r := range x.Relationships {
			rels[i] = nested(r)
		}
		return document(pair{"nodes", wire.Tagged("array", nodes)}, pair{"relationships", wire.Tagged("array", rels)})
	case dbtype.Point2D:
		return document(pair{"srid", int64(x.SpatialRefId)}, pair{"x", nested(x.X)}, pair{"y", nested(x.Y)})
	case dbtype.Point3D:
		return document(pair{"srid", int64(x.SpatialRefId)}, pair{"x", nested(x.X)}, pair{"y", nested(x.Y)}, pair{"z", nested(x.Z)})
	case dbtype.Time:
		return x.String()
	case fmt.Stringer:
		return x.String()
	}
	return fmt.Sprint(v)
}
