// Package rpc is the sidecar harness: it owns stdio, ids, cancellation and panics,
// so an engine only implements Engine, Conn and Cursor.
package rpc

import (
	"context"
	"encoding/json"

	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

type Info struct {
	Engine   string
	Version  string
	Language json.RawMessage
	Caps     uint32
}

type Engine interface {
	Info() Info
	Connect(ctx context.Context, p wire.ConnectParams) (Conn, wire.Server, error)
}

// A Conn is used by one request at a time per cursor, but requests on it may overlap.
type Conn interface {
	Ping(ctx context.Context) error
	// Execute returns a nil Cursor for an ack. ctx lives as long as the cursor does.
	Execute(ctx context.Context, p wire.ExecuteParams, args []any) (Cursor, wire.Shape, error)
	SetReadOnly(ctx context.Context, on bool) (string, error)
	Children(ctx context.Context, p wire.ChildrenParams) ([]wire.Node, error)
	Describe(ctx context.Context, path []string) (wire.DescribeReply, error)
	Close() error
}

// A Conn may implement Transactor: one transaction at a time, Execute runs inside it, Close rolls it back.
type Transactor interface {
	Begin(ctx context.Context, p wire.BeginParams) error
	Commit(ctx context.Context) error
	Rollback(ctx context.Context) error
}

// Only an Engine that sends every connection through ConnectParams.Dial implements Tunneller; others refuse a tunnel.
type Tunneller interface {
	Tunnels()
}

// Fetch returns at most hint.MaxRows rows; done means no further rows exist.
type Cursor interface {
	Fetch(ctx context.Context, hint wire.FetchParams) (rows [][]any, done bool, err error)
	Close() error
}

// A Resumable cursor says where the next unread row is, as ExecuteParams.Resume takes it.
type Resumable interface {
	Resume() []byte
}

// A ResumingConn honours ExecuteParams.Resume; the harness refuses a resume for any other Conn.
type ResumingConn interface {
	ResumesCursors()
}
