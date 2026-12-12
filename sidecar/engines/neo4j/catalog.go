package main

import (
	"context"
	"slices"
	"strings"

	"github.com/neo4j/neo4j-go-driver/v5/neo4j"

	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

func (c *neoConn) read(ctx context.Context, query string, params map[string]any) ([]*neo4j.Record, error) {
	session := c.session(ctx, true, 1000)
	defer session.Close(context.Background())
	result, err := session.Run(ctx, query, params)
	if err != nil {
		return nil, queryError(ctx, err)
	}
	records, err := result.Collect(ctx)
	return records, queryError(ctx, err)
}

// Children lists labels and relationship types at the root, and a label's or type's property keys under it.
func (c *neoConn) Children(ctx context.Context, p wire.ChildrenParams) ([]wire.Node, error) {
	prefix := ""
	if p.Prefix != nil {
		prefix = *p.Prefix
	}
	params := map[string]any{"prefix": prefix, "limit": int64(max(p.Limit, 1))}
	switch len(p.Path) {
	case 0:
		records, err := c.read(ctx, `CALL db.labels() YIELD label WHERE label STARTS WITH $prefix
			RETURN label AS name, 'Table' AS kind ORDER BY name LIMIT $limit
			UNION ALL
			CALL db.relationshipTypes() YIELD relationshipType WHERE relationshipType STARTS WITH $prefix
			RETURN relationshipType AS name, 'Other' AS kind ORDER BY name LIMIT $limit`, params)
		if err != nil {
			return nil, err
		}
		var nodes []wire.Node
		for _, r := range records {
			if len(nodes) == int(max(p.Limit, 1)) {
				break
			}
			name, _ := r.Values[0].(string)
			kind, _ := r.Values[1].(string)
			nodes = append(nodes, wire.Node{Path: []string{name}, Kind: kind, HasChildren: true})
		}
		return nodes, nil
	case 1:
		props, err := c.properties(ctx, p.Path[0])
		if err != nil {
			return nil, err
		}
		var nodes []wire.Node
		for _, f := range props {
			if strings.HasPrefix(f.Name, prefix) && len(nodes) < int(max(p.Limit, 1)) {
				nodes = append(nodes, wire.Node{Path: []string{p.Path[0], f.Name}, Kind: wire.KindColumn})
			}
		}
		return nodes, nil
	}
	return nil, nil
}

// properties merges what the schema procedures saw on nodes with the label and relationships of the type.
func (c *neoConn) properties(ctx context.Context, name string) ([]wire.Field, error) {
	records, err := c.read(ctx, `CALL db.schema.nodeTypeProperties() YIELD nodeLabels, propertyName, propertyTypes, mandatory
		WHERE $name IN nodeLabels AND propertyName IS NOT NULL
		RETURN propertyName, propertyTypes, mandatory
		UNION ALL
		CALL db.schema.relTypeProperties() YIELD relType, propertyName, propertyTypes, mandatory
		WHERE relType = $rel AND propertyName IS NOT NULL
		RETURN propertyName, propertyTypes, mandatory`,
		map[string]any{"name": name, "rel": ":`" + strings.ReplaceAll(name, "`", "``") + "`"})
	if err != nil {
		return nil, err
	}
	seen := map[string]int{}
	var fields []wire.Field
	for _, r := range records {
		prop, _ := r.Values[0].(string)
		var types []string
		if list, ok := r.Values[1].([]any); ok {
			for _, t := range list {
				if s, ok := t.(string); ok {
					types = append(types, s)
				}
			}
		}
		mandatory, _ := r.Values[2].(bool)
		native := strings.Join(types, " | ")
		if i, ok := seen[prop]; ok {
			fields[i].Nullable = fields[i].Nullable || !mandatory
			continue
		}
		seen[prop] = len(fields)
		fields = append(fields, wire.Field{Name: prop, Logical: logicalForType(types), Nullable: !mandatory, NativeType: &native})
	}
	slices.SortFunc(fields, func(a, b wire.Field) int { return strings.Compare(a.Name, b.Name) })
	return fields, nil
}

// logicalForType maps the schema procedures' type names, such as `String` or `LongArray`, when there is one.
func logicalForType(types []string) string {
	if len(types) != 1 {
		return wire.Unknown
	}
	switch t := types[0]; {
	case strings.HasSuffix(t, "Array"):
		return wire.Array
	case t == "String":
		return wire.Str
	case t == "Long":
		return wire.I64
	case t == "Double":
		return wire.F64
	case t == "Boolean":
		return wire.Bool
	case t == "Date":
		return wire.Date
	case t == "LocalTime":
		return wire.Time
	case t == "DateTime", t == "LocalDateTime":
		return wire.Timestamp
	case t == "Duration":
		return wire.Interval
	case t == "Point":
		return wire.Document
	}
	return wire.Str
}

func (c *neoConn) Describe(ctx context.Context, path []string) (wire.DescribeReply, error) {
	if len(path) != 1 {
		return wire.DescribeReply{}, wire.Errorf(wire.KindUnsupported, "describe needs a label")
	}
	fields, err := c.properties(ctx, path[0])
	if err != nil {
		return wire.DescribeReply{}, err
	}
	if len(fields) == 0 {
		return wire.DescribeReply{}, wire.Errorf(wire.KindQuery, "no nodes or relationships of %s carry properties", path[0])
	}
	return wire.DescribeReply{Node: wire.Node{Path: path, Kind: wire.KindTable, HasChildren: true}, Fields: fields}, nil
}
