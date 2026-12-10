package main

import (
	"context"

	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

func (c *chConn) Children(ctx context.Context, p wire.ChildrenParams) ([]wire.Node, error) {
	prefix := ""
	if p.Prefix != nil {
		prefix = *p.Prefix
	}
	limit := uint64(max(p.Limit, 1))
	var query string
	var args []any
	switch len(p.Path) {
	case 0:
		query = `SELECT name, 'Database' FROM system.databases
			WHERE startsWith(name, ?) ORDER BY name LIMIT ?`
		args = []any{prefix, limit}
	case 1:
		query = `SELECT name, if(engine LIKE '%View', 'View', 'Table') FROM system.tables
			WHERE database = ? AND startsWith(name, ?) ORDER BY name LIMIT ?`
		args = []any{p.Path[0], prefix, limit}
	case 2:
		query = `SELECT name, 'Column' FROM system.columns
			WHERE database = ? AND table = ? AND startsWith(name, ?) ORDER BY position LIMIT ?`
		args = []any{p.Path[0], p.Path[1], prefix, limit}
	default:
		return nil, nil
	}
	rows, err := c.conn.Query(ctx, query, args...)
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

func (c *chConn) Describe(ctx context.Context, path []string) (wire.DescribeReply, error) {
	if len(path) != 2 {
		return wire.DescribeReply{}, wire.Errorf(wire.KindUnsupported, "describe needs database.table")
	}
	rows, err := c.conn.Query(ctx, `SELECT name, type FROM system.columns
		WHERE database = ? AND table = ? ORDER BY position`, path[0], path[1])
	if err != nil {
		return wire.DescribeReply{}, queryError(ctx, err)
	}
	defer rows.Close()
	reply := wire.DescribeReply{Node: wire.Node{Path: path, Kind: wire.KindTable, HasChildren: true}}
	for rows.Next() {
		var name, native string
		if err := rows.Scan(&name, &native); err != nil {
			return wire.DescribeReply{}, queryError(ctx, err)
		}
		_, nullable := unwrap(native)
		reply.Fields = append(reply.Fields, wire.Field{
			Name:       name,
			Logical:    logicalFor(native),
			Nullable:   nullable,
			NativeType: &native,
		})
	}
	if err := queryError(ctx, rows.Err()); err != nil {
		return wire.DescribeReply{}, err
	}
	if len(reply.Fields) == 0 {
		return wire.DescribeReply{}, wire.Errorf(wire.KindQuery, "no table %s.%s", path[0], path[1])
	}
	return reply, nil
}
