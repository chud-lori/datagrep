package main

import (
	"context"
	"sort"
	"strings"

	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

// Key columns first, in key order, then the rest by name: the order CREATE TABLE shows them in.
var kindOrder = map[string]int{"partition_key": 0, "clustering": 1, "static": 2, "regular": 3}

type columnRow struct {
	name, kind, native string
	position           int
}

func (c *cassConn) columns(ctx context.Context, keyspace, table string) ([]columnRow, error) {
	iter := c.session.Query(`SELECT column_name, kind, position, type FROM system_schema.columns
		WHERE keyspace_name = ? AND table_name = ?`, keyspace, table).WithContext(ctx).Iter()
	var out []columnRow
	var r columnRow
	for iter.Scan(&r.name, &r.kind, &r.position, &r.native) {
		out = append(out, r)
	}
	if err := iter.Close(); err != nil {
		return nil, queryError(ctx, err)
	}
	sort.SliceStable(out, func(i, j int) bool {
		a, b := out[i], out[j]
		if kindOrder[a.kind] != kindOrder[b.kind] {
			return kindOrder[a.kind] < kindOrder[b.kind]
		}
		if a.position != b.position {
			return a.position < b.position
		}
		return a.name < b.name
	})
	return out, nil
}

// names runs a one-column query; CQL has no prefix match, so the caller filters.
func (c *cassConn) names(ctx context.Context, query string, args ...any) ([]string, error) {
	iter := c.session.Query(query, args...).WithContext(ctx).Iter()
	var out []string
	var name string
	for iter.Scan(&name) {
		out = append(out, name)
	}
	return out, queryError(ctx, iter.Close())
}

func (c *cassConn) Children(ctx context.Context, p wire.ChildrenParams) ([]wire.Node, error) {
	type child struct{ name, kind string }
	var found []child
	switch len(p.Path) {
	case 0:
		names, err := c.names(ctx, "SELECT keyspace_name FROM system_schema.keyspaces")
		if err != nil {
			return nil, err
		}
		for _, n := range names {
			found = append(found, child{n, wire.KindDatabase})
		}
	case 1:
		tables, err := c.names(ctx, "SELECT table_name FROM system_schema.tables WHERE keyspace_name = ?", p.Path[0])
		if err != nil {
			return nil, err
		}
		views, err := c.names(ctx, "SELECT view_name FROM system_schema.views WHERE keyspace_name = ?", p.Path[0])
		if err != nil {
			return nil, err
		}
		for _, n := range tables {
			found = append(found, child{n, wire.KindTable})
		}
		for _, n := range views {
			found = append(found, child{n, wire.KindView})
		}
		sort.Slice(found, func(i, j int) bool { return found[i].name < found[j].name })
	case 2:
		cols, err := c.columns(ctx, p.Path[0], p.Path[1])
		if err != nil {
			return nil, err
		}
		for _, col := range cols {
			found = append(found, child{col.name, wire.KindColumn})
		}
	default:
		return nil, nil
	}
	if len(p.Path) == 0 {
		sort.Slice(found, func(i, j int) bool { return found[i].name < found[j].name })
	}
	limit := int(max(p.Limit, 1))
	var nodes []wire.Node
	for _, f := range found {
		if p.Prefix != nil && !strings.HasPrefix(f.name, *p.Prefix) {
			continue
		}
		if len(nodes) == limit {
			break
		}
		path := append(append([]string{}, p.Path...), f.name)
		nodes = append(nodes, wire.Node{Path: path, Kind: f.kind, HasChildren: f.kind != wire.KindColumn})
	}
	return nodes, nil
}

func (c *cassConn) Describe(ctx context.Context, path []string) (wire.DescribeReply, error) {
	if len(path) != 2 {
		return wire.DescribeReply{}, wire.Errorf(wire.KindUnsupported, "describe needs keyspace.table")
	}
	cols, err := c.columns(ctx, path[0], path[1])
	if err != nil {
		return wire.DescribeReply{}, err
	}
	if len(cols) == 0 {
		return wire.DescribeReply{}, wire.Errorf(wire.KindQuery, "no table %s.%s", path[0], path[1])
	}
	reply := wire.DescribeReply{Node: wire.Node{Path: path, Kind: wire.KindTable, HasChildren: true}}
	var partition, clustering []string
	for _, col := range cols {
		native := col.native
		reply.Fields = append(reply.Fields, wire.Field{
			Name:       col.name,
			Logical:    logicalFor(native),
			Nullable:   col.kind != "partition_key" && col.kind != "clustering",
			NativeType: &native,
		})
		switch col.kind {
		case "partition_key":
			partition = append(partition, col.name)
		case "clustering":
			clustering = append(clustering, col.name)
		}
	}
	reply.Extra = append(reply.Extra, [2]string{"partition key", strings.Join(partition, ", ")})
	if len(clustering) > 0 {
		reply.Extra = append(reply.Extra, [2]string{"clustering columns", strings.Join(clustering, ", ")})
	}
	return reply, nil
}
