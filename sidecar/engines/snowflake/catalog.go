package main

import (
	"context"
	"database/sql"
	"fmt"
	"strings"

	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

func quote(name string) string {
	return `"` + strings.ReplaceAll(name, `"`, `""`) + `"`
}

func quotePath(path []string) string {
	parts := make([]string, len(path))
	for i, p := range path {
		parts[i] = quote(p)
	}
	return strings.Join(parts, ".")
}

// show runs a SHOW or DESCRIBE and returns each row keyed by lower-case column name.
func show(ctx context.Context, conn *sql.Conn, query string) ([]map[string]string, error) {
	rows, err := conn.QueryContext(ctx, query)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	cols, err := rows.Columns()
	if err != nil {
		return nil, err
	}
	var out []map[string]string
	for rows.Next() {
		vals := make([]any, len(cols))
		ptrs := make([]any, len(cols))
		for i := range vals {
			ptrs[i] = &vals[i]
		}
		if err := rows.Scan(ptrs...); err != nil {
			return nil, err
		}
		row := make(map[string]string, len(cols))
		for i, c := range cols {
			if vals[i] != nil {
				row[strings.ToLower(c)] = fmt.Sprint(vals[i])
			}
		}
		out = append(out, row)
	}
	return out, rows.Err()
}

// Children walks database, schema, table and column through SHOW and DESCRIBE, which need no warehouse.
func (c *sfConn) Children(ctx context.Context, p wire.ChildrenParams) ([]wire.Node, error) {
	prefix := ""
	if p.Prefix != nil {
		prefix = *p.Prefix
	}
	var query, kind string
	switch len(p.Path) {
	case 0:
		query, kind = "SHOW TERSE DATABASES", wire.KindDatabase
	case 1:
		query, kind = "SHOW TERSE SCHEMAS IN DATABASE "+quotePath(p.Path), wire.KindSchema
	case 2:
		query = "SHOW TERSE OBJECTS IN SCHEMA " + quotePath(p.Path)
	case 3:
		query, kind = "DESCRIBE TABLE "+quotePath(p.Path), wire.KindColumn
	default:
		return nil, nil
	}
	rows, err := show(ctx, c.conn, query)
	if err != nil {
		return nil, queryError(ctx, err)
	}
	var nodes []wire.Node
	for _, r := range rows {
		if len(nodes) >= int(max(p.Limit, 1)) {
			break
		}
		name := r["name"]
		if !strings.HasPrefix(name, prefix) {
			continue
		}
		k := kind
		if k == "" {
			k = wire.KindTable
			if strings.Contains(r["kind"], "VIEW") {
				k = wire.KindView
			}
		}
		path := append(append([]string{}, p.Path...), name)
		nodes = append(nodes, wire.Node{Path: path, Kind: k, HasChildren: k != wire.KindColumn})
	}
	return nodes, nil
}

func (c *sfConn) Describe(ctx context.Context, path []string) (wire.DescribeReply, error) {
	if len(path) != 3 {
		return wire.DescribeReply{}, wire.Errorf(wire.KindUnsupported, "describe needs database.schema.table")
	}
	rows, err := show(ctx, c.conn, "DESCRIBE TABLE "+quotePath(path))
	if err != nil {
		return wire.DescribeReply{}, queryError(ctx, err)
	}
	reply := wire.DescribeReply{Node: wire.Node{Path: path, Kind: wire.KindTable, HasChildren: true}}
	for _, r := range rows {
		native := r["type"]
		reply.Fields = append(reply.Fields, wire.Field{
			Name:       r["name"],
			Logical:    logicalFor(native, -1),
			Nullable:   r["null?"] != "N",
			NativeType: &native,
		})
	}
	return reply, nil
}
