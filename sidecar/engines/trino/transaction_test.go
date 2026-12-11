package main

import (
	"context"
	"errors"
	"fmt"
	"net"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

func TestATunnelThatCannotDialNeverFallsBackToADirectDial(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	dialled := make(chan struct{}, 8)
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			dialled <- struct{}{}
			c.Close()
		}
	}()
	port := ln.Addr().(*net.TCPAddr).Port
	broken := func(context.Context, string) (net.Conn, error) {
		return nil, errors.New("ssh tunnel: channel open refused")
	}
	for _, dial := range []func(context.Context, string) (net.Conn, error){broken, nil} {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		c, _, err := engine{}.Connect(ctx, wire.ConnectParams{
			Config: map[string]any{"host": "127.0.0.1", "port": float64(port), "user": "alice"},
			Tunnel: true,
			Dial:   dial,
		})
		cancel()
		if err == nil {
			c.Close()
			t.Fatal("connected without the tunnel")
		}
	}
	select {
	case <-dialled:
		t.Fatal("the engine dialled the server directly")
	case <-time.After(300 * time.Millisecond):
	}
}

func TestAnUnknownIsolationLevelIsRefusedBeforeTheServer(t *testing.T) {
	c := &trinoConn{}
	bad := "snapshot"
	err := c.Begin(context.Background(), wire.BeginParams{Isolation: &bad})
	var we *wire.Error
	if !errors.As(err, &we) || we.Kind != wire.KindUnsupported {
		t.Fatalf("got %v", err)
	}
}

// liveVia connects through dial, with a host only the dialer can reach.
func liveVia(t *testing.T, dial func(context.Context, string) (net.Conn, error)) rpc.Conn {
	spec := strings.Fields(os.Getenv("DATAGREP_TRINO"))
	if len(spec) != 2 {
		t.Skip("DATAGREP_TRINO not set")
	}
	c, _, err := engine{}.Connect(context.Background(), wire.ConnectParams{
		Config: map[string]any{"host": "coordinator.invalid", "port": float64(8080), "user": spec[1], "catalog": "memory", "schema": "default"},
		Tunnel: true,
		Dial: func(ctx context.Context, addr string) (net.Conn, error) {
			if addr != "coordinator.invalid:8080" {
				return nil, fmt.Errorf("dialled %q", addr)
			}
			return dial(ctx, spec[0])
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Close() })
	return c
}

func TestLiveEveryRequestRidesTheTunnel(t *testing.T) {
	dials := 0
	c := liveVia(t, func(ctx context.Context, addr string) (net.Conn, error) {
		dials++
		return (&net.Dialer{}).DialContext(ctx, "tcp", addr)
	})
	if n := len(exec(t, c, "SELECT * FROM tpch.tiny.nation")); n != 25 {
		t.Fatalf("got %d rows", n)
	}
	if dials == 0 {
		t.Fatal("nothing went through the dialer")
	}
}

func liveTable(t *testing.T, c rpc.Conn) string {
	table := fmt.Sprintf("dg_tx_%d", time.Now().UnixNano())
	exec(t, c, "CREATE TABLE "+table+" (x bigint)")
	t.Cleanup(func() {
		ctx := context.Background()
		c.(rpc.Transactor).Rollback(ctx)
		c.SetReadOnly(ctx, false)
		c.Execute(ctx, wire.ExecuteParams{Text: "DROP TABLE IF EXISTS " + table}, nil)
	})
	return table
}

func count(t *testing.T, c rpc.Conn, table string) int64 {
	return exec(t, c, "SELECT count(*) FROM "+table)[0][0].(int64)
}

// explicit maps each open explicit transaction on the server to its read_only and isolation_level.
func explicit(t *testing.T, c rpc.Conn) map[string][]any {
	t.Helper()
	open := map[string][]any{}
	for _, r := range exec(t, c, "SELECT transaction_id, read_only, isolation_level FROM system.runtime.transactions WHERE auto_commit_context = false") {
		open[r[0].(string)] = r[1:]
	}
	return open
}

// begin opens a transaction and finds it among the server's, so other clients' transactions do not count.
func begin(t *testing.T, c rpc.Conn, p wire.BeginParams) (string, []any) {
	t.Helper()
	before := explicit(t, c)
	if err := c.(rpc.Transactor).Begin(context.Background(), p); err != nil {
		t.Fatal(err)
	}
	var id string
	for tid := range explicit(t, c) {
		if _, old := before[tid]; !old {
			if id != "" {
				t.Fatal("two new transactions appeared")
			}
			id = tid
		}
	}
	if id == "" {
		t.Fatal("no new transaction appeared")
	}
	return id, explicit(t, c)[id]
}

// The memory catalog takes writes only in autocommit, so this checks the transactions themselves, not their writes.
func TestLiveTransactionsBeginCommitAndRollBack(t *testing.T) {
	c := live(t)
	tx := c.(rpc.Transactor)
	ctx := context.Background()
	table := liveTable(t, c)
	exec(t, c, "INSERT INTO "+table+" VALUES (1)")

	id, mode := begin(t, c, wire.BeginParams{})
	if mode[0] != false {
		t.Fatalf("read_only %v", mode[0])
	}
	if err := tx.Begin(ctx, wire.BeginParams{}); err == nil {
		t.Fatal("a second transaction opened on the same connection")
	}
	if n := count(t, c, table); n != 1 {
		t.Fatalf("count %d", n)
	}
	if err := tx.Commit(ctx); err != nil {
		t.Fatal(err)
	}
	if _, open := explicit(t, c)[id]; open {
		t.Fatal("the transaction outlived its commit")
	}
	if err := tx.Commit(ctx); err == nil {
		t.Fatal("committed a transaction that was not open")
	}
	serializable := "serializable"
	id, mode = begin(t, c, wire.BeginParams{Isolation: &serializable})
	if mode[1] != "SERIALIZABLE" {
		t.Fatalf("isolation %v", mode[1])
	}
	if err := tx.Rollback(ctx); err != nil {
		t.Fatal(err)
	}
	if _, open := explicit(t, c)[id]; open {
		t.Fatal("the transaction outlived its rollback")
	}
}

func TestLiveAReadOnlyConnectionOnlyBeginsReadOnly(t *testing.T) {
	c := live(t)
	ctx := context.Background()
	table := liveTable(t, c)
	if _, err := c.SetReadOnly(ctx, true); err != nil {
		t.Fatal(err)
	}
	if _, mode := begin(t, c, wire.BeginParams{ReadOnly: false}); mode[0] != true {
		t.Fatalf("read_only %v", mode[0])
	}
	if _, _, err := c.Execute(ctx, wire.ExecuteParams{Text: "INSERT INTO " + table + " VALUES (1)"}, nil); err == nil {
		t.Fatal("a write ran in a read-only connection's transaction")
	}
	c.(rpc.Transactor).Rollback(ctx)
	if _, err := c.SetReadOnly(ctx, false); err != nil {
		t.Fatal(err)
	}
	if n := count(t, c, table); n != 0 {
		t.Fatalf("count %d", n)
	}
}

func TestLiveTurningReadOnlyOnInsideAReadWriteTransactionStopsIt(t *testing.T) {
	c := live(t)
	tx := c.(rpc.Transactor)
	ctx := context.Background()
	if err := tx.Begin(ctx, wire.BeginParams{}); err != nil {
		t.Fatal(err)
	}
	c.SetReadOnly(ctx, true)
	defer c.SetReadOnly(ctx, false)
	defer tx.Rollback(ctx)
	if _, _, err := c.Execute(ctx, wire.ExecuteParams{Text: "SELECT 1"}, nil); err == nil || !strings.Contains(err.Error(), "read-write") {
		t.Fatalf("got %v", err)
	}
}

func TestLiveClosingTheConnectionRollsBack(t *testing.T) {
	c := live(t)
	id, _ := begin(t, c, wire.BeginParams{})
	c.Close()
	if _, open := explicit(t, live(t))[id]; open {
		t.Fatal("the transaction outlived its connection")
	}
}
