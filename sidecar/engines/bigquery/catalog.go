package main

import (
	"context"
	"errors"
	"strings"

	"cloud.google.com/go/bigquery"
	"google.golang.org/api/iterator"

	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

// Children walks the profile's project: datasets, then tables, then columns.
func (c *bqConn) Children(ctx context.Context, p wire.ChildrenParams) ([]wire.Node, error) {
	prefix := ""
	if p.Prefix != nil {
		prefix = *p.Prefix
	}
	limit := int(max(p.Limit, 1))
	var nodes []wire.Node
	add := func(name, kind string) bool {
		if strings.HasPrefix(name, prefix) {
			path := append(append([]string{}, p.Path...), name)
			nodes = append(nodes, wire.Node{Path: path, Kind: kind, HasChildren: kind != wire.KindColumn})
		}
		return len(nodes) < limit
	}
	switch len(p.Path) {
	case 0:
		it := c.client.Datasets(ctx)
		for {
			ds, err := it.Next()
			if errors.Is(err, iterator.Done) {
				break
			}
			if err != nil {
				return nil, queryError(ctx, err)
			}
			if !add(ds.DatasetID, wire.KindSchema) {
				break
			}
		}
	case 1:
		it := c.client.Dataset(p.Path[0]).Tables(ctx)
		for {
			t, err := it.Next()
			if errors.Is(err, iterator.Done) {
				break
			}
			if err != nil {
				return nil, queryError(ctx, err)
			}
			if !add(t.TableID, wire.KindTable) {
				break
			}
		}
	case 2:
		meta, err := c.client.Dataset(p.Path[0]).Table(p.Path[1]).Metadata(ctx)
		if err != nil {
			return nil, queryError(ctx, err)
		}
		for _, f := range meta.Schema {
			if !add(f.Name, wire.KindColumn) {
				break
			}
		}
	}
	return nodes, nil
}

func (c *bqConn) Describe(ctx context.Context, path []string) (wire.DescribeReply, error) {
	if len(path) != 2 {
		return wire.DescribeReply{}, wire.Errorf(wire.KindUnsupported, "describe needs dataset.table")
	}
	meta, err := c.client.Dataset(path[0]).Table(path[1]).Metadata(ctx)
	if err != nil {
		return wire.DescribeReply{}, queryError(ctx, err)
	}
	kind := wire.KindTable
	if meta.Type == bigquery.ViewTable || meta.Type == bigquery.MaterializedView {
		kind = wire.KindView
	}
	return wire.DescribeReply{
		Node:   wire.Node{Path: path, Kind: kind, HasChildren: true},
		Fields: fields(meta.Schema),
	}, nil
}
