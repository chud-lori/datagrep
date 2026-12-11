package main

import (
	"context"
	"fmt"
	"strings"

	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

// Children walks catalog, schema, table and column through system.jdbc, whose filters take bound parameters.
func (c *trinoConn) Children(ctx context.Context, p wire.ChildrenParams) ([]wire.Node, error) {
	prefix := ""
	if p.Prefix != nil {
		prefix = *p.Prefix
	}
	limit := max(p.Limit, 1)
	var query string
	var args []any
	switch len(p.Path) {
	case 0:
		query = `SELECT table_cat, 'Database' FROM system.jdbc.catalogs
			WHERE starts_with(table_cat, ?) ORDER BY 1 LIMIT %d`
		args = []any{prefix}
	case 1:
		query = `SELECT table_schem, 'Schema' FROM system.jdbc.schemas
			WHERE table_catalog = ? AND starts_with(table_schem, ?) ORDER BY 1 LIMIT %d`
		args = []any{p.Path[0], prefix}
	case 2:
		query = `SELECT table_name, if(table_type = 'VIEW', 'View', 'Table') FROM system.jdbc.tables
			WHERE table_cat = ? AND table_schem = ? AND starts_with(table_name, ?) ORDER BY 1 LIMIT %d`
		args = []any{p.Path[0], p.Path[1], prefix}
	case 3:
		query = `SELECT column_name, 'Column' FROM system.jdbc.columns
			WHERE table_cat = ? AND table_schem = ? AND table_name = ? AND starts_with(column_name, ?)
			ORDER BY ordinal_position LIMIT %d`
		args = []any{p.Path[0], p.Path[1], p.Path[2], prefix}
	default:
		return nil, nil
	}
	rows, err := c.conn.QueryContext(ctx, fmt.Sprintf(query, limit), args...)
	if err != nil {
		return nil, queryError(ctx, err)
	}
	defer rows.Close()
	var nodes []wire.Node
	for rows.Next() {
		var name, kind string
		if err := rows.Scan(&name, &kind); err != nil {
			return nil, queryError(ctx, err)
		}
		path := append(append([]string{}, p.Path...), name)
		nodes = append(nodes, wire.Node{Path: path, Kind: kind, HasChildren: kind != wire.KindColumn})
	}
	return nodes, queryError(ctx, rows.Err())
}

func (c *trinoConn) Describe(ctx context.Context, path []string) (wire.DescribeReply, error) {
	if len(path) != 3 {
		return wire.DescribeReply{}, wire.Errorf(wire.KindUnsupported, "describe needs catalog.schema.table")
	}
	rows, err := c.conn.QueryContext(ctx, `SELECT column_name, type_name, is_nullable FROM system.jdbc.columns
		WHERE table_cat = ? AND table_schem = ? AND table_name = ? ORDER BY ordinal_position`, path[0], path[1], path[2])
	if err != nil {
		return wire.DescribeReply{}, queryError(ctx, err)
	}
	defer rows.Close()
	reply := wire.DescribeReply{Node: wire.Node{Path: path, Kind: wire.KindTable, HasChildren: true}}
	for rows.Next() {
		var name, native, nullable string
		if err := rows.Scan(&name, &native, &nullable); err != nil {
			return wire.DescribeReply{}, queryError(ctx, err)
		}
		reply.Fields = append(reply.Fields, wire.Field{
			Name:       name,
			Logical:    logicalFor(native),
			Nullable:   !strings.EqualFold(nullable, "NO"),
			NativeType: &native,
		})
	}
	if err := queryError(ctx, rows.Err()); err != nil {
		return wire.DescribeReply{}, err
	}
	if len(reply.Fields) == 0 {
		return wire.DescribeReply{}, wire.Errorf(wire.KindQuery, "no table %s.%s.%s", path[0], path[1], path[2])
	}
	return reply, nil
}
