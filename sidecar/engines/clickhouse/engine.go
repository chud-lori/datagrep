package main

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"fmt"
	"net"
	"strconv"
	"strings"
	"sync/atomic"
	"time"

	"github.com/ClickHouse/clickhouse-go/v2"
	"github.com/ClickHouse/clickhouse-go/v2/lib/driver"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

const version = "0.5.4"

// ClickHouse exception codes the parent sees as something other than a query error.
const (
	codeUnknownUser          = 192
	codeQueryWasCancelled    = 394
	codeAuthenticationFailed = 516
)

// Below one MergeTree granule the server's own processing slows: 1.9x at 500 rows on a 200M-row aggregation.
const minBlockRows = 8192

type engine struct{}

func (engine) Tunnels() {}

// rootCAs nil verifies against the system trust store; tests swap in their own CA.
var rootCAs *x509.CertPool

func (engine) Info() rpc.Info {
	return rpc.Info{
		Engine:   "clickhouse",
		Version:  version,
		Language: wire.LanguageClickhouse,
		// clickhouse-go sends a native Cancel packet when a query's context ends.
		Caps: wire.CapServerCancel | wire.CapSchemaDeclared | wire.CapReadOnlySession | wire.CapPositionalParams,
	}
}

func str(cfg map[string]any, key string) string {
	s, _ := cfg[key].(string)
	return s
}

func (engine) Connect(ctx context.Context, p wire.ConnectParams) (rpc.Conn, wire.Server, error) {
	host, user, database := str(p.Config, "host"), str(p.Config, "user"), str(p.Config, "database")
	port := 9000
	if n, ok := p.Config["port"].(float64); ok && n > 0 {
		port = int(n)
	}
	if host == "" || user == "" {
		return nil, wire.Server{}, wire.Errorf(wire.KindConfig, "host and user are required")
	}
	opts := &clickhouse.Options{
		Addr: []string{net.JoinHostPort(host, strconv.Itoa(port))},
		Auth: clickhouse.Auth{
			Database: database,
			Username: user,
			Password: p.Secrets["password"].Reveal(),
		},
		MaxOpenConns: 1,
		MaxIdleConns: 1,
	}
	switch on := p.Config["tls"].(type) {
	case bool:
		if on {
			opts.TLS = &tls.Config{ServerName: host, MinVersion: tls.VersionTLS12, RootCAs: rootCAs}
		}
	case nil:
	default:
		return nil, wire.Server{}, wire.Errorf(wire.KindConfig, "tls must be true or false, not %v", on)
	}
	if deadline, ok := ctx.Deadline(); ok {
		opts.DialTimeout = time.Until(deadline)
	}
	if p.Tunnel {
		if p.Dial == nil {
			return nil, wire.Server{}, wire.Errorf(wire.KindConnect, "SSH tunnel unavailable")
		}
		opts.DialContext = tunnelDial(p.Dial, opts.TLS)
	}
	if p.ApplicationName != nil {
		opts.ClientInfo.Products = append(opts.ClientInfo.Products, struct {
			Name    string
			Version string
		}{*p.ApplicationName, version})
	}
	conn, err := clickhouse.Open(opts)
	if err != nil {
		return nil, wire.Server{}, wire.Errorf(wire.KindConfig, "%v", err)
	}
	if err := conn.Ping(ctx); err != nil {
		conn.Close()
		return nil, wire.Server{}, connectError(err)
	}
	// A readonly=1 user may change no setting at all, so it gets no per-query settings.
	var readonly uint8
	if err := conn.QueryRow(ctx, "SELECT getSetting('readonly')").Scan(&readonly); err != nil {
		conn.Close()
		return nil, wire.Server{}, connectError(err)
	}
	server := wire.Server{Product: "ClickHouse", Version: "unknown"}
	if v, err := conn.ServerVersion(); err == nil {
		server.Version = fmt.Sprintf("%d.%d.%d", v.Version.Major, v.Version.Minor, v.Version.Patch)
		if v.Timezone != nil {
			server.Details = append(server.Details, [2]string{"timezone", v.Timezone.String()})
		}
	}
	return &chConn{conn: conn, lockedSettings: readonly == 1}, server, nil
}

// clickhouse-go skips its own TLS when DialContext is set, so the handshake happens here.
func tunnelDial(dial func(context.Context, string) (net.Conn, error), cfg *tls.Config) func(context.Context, string) (net.Conn, error) {
	return func(ctx context.Context, addr string) (net.Conn, error) {
		conn, err := dial(ctx, addr)
		if err != nil || cfg == nil {
			return conn, err
		}
		tc := tls.Client(conn, cfg)
		if err := tc.HandshakeContext(ctx); err != nil {
			conn.Close()
			return nil, err
		}
		return tc, nil
	}
}

func connectError(err error) error {
	var ex *clickhouse.Exception
	var verify *tls.CertificateVerificationError
	var record tls.RecordHeaderError
	var alert tls.AlertError
	if errors.As(err, &verify) || errors.As(err, &record) || errors.As(err, &alert) {
		return wire.Errorf(wire.KindTLS, "%v", err)
	}
	if errors.As(err, &ex) {
		kind := wire.KindConnect
		if ex.Code == codeAuthenticationFailed || ex.Code == codeUnknownUser {
			kind = wire.KindAuth
		}
		return wire.Errorf(kind, "%s", ex.Message).WithCode(strconv.Itoa(int(ex.Code)))
	}
	if errors.Is(err, context.DeadlineExceeded) {
		return wire.Errorf(wire.KindTimeout, "connect timed out")
	}
	return wire.Errorf(wire.KindConnect, "%v", err)
}

func queryError(ctx context.Context, err error) error {
	if err == nil {
		return nil
	}
	var ex *clickhouse.Exception
	if errors.As(err, &ex) {
		if ex.Code == codeQueryWasCancelled || ctx.Err() != nil {
			return wire.Errorf(wire.KindCancelled, "%s", ex.Message)
		}
		return wire.Errorf(wire.KindQuery, "%s", ex.Message).WithCode(strconv.Itoa(int(ex.Code)))
	}
	if ctx.Err() != nil {
		return ctx.Err()
	}
	return err
}

type chConn struct {
	conn           driver.Conn
	readOnly       atomic.Bool
	lockedSettings bool
}

func (c *chConn) Ping(ctx context.Context) error {
	return queryError(ctx, c.conn.Ping(ctx))
}

func (c *chConn) Close() error { return c.conn.Close() }

// The server enforces read-only: every statement carries readonly=2, or the user's own stricter readonly=1.
func (c *chConn) SetReadOnly(_ context.Context, on bool) (string, error) {
	c.readOnly.Store(on)
	return wire.EnforcementServer, nil
}

// clickhouse-go buffers whole server blocks, so the block size follows the parent's fetch size.
func (c *chConn) settings(p wire.ExecuteParams) clickhouse.Settings {
	s := clickhouse.Settings{}
	if (p.ReadOnlyAssert || c.readOnly.Load()) && !c.lockedSettings {
		s["readonly"] = 2
	}
	if p.FetchRows > 0 && !c.lockedSettings {
		s["max_block_size"] = max(p.FetchRows, minBlockRows)
	}
	return s
}

// leadingKeyword skips comments and opening parentheses to the first word.
func leadingKeyword(text string) string {
	t := text
	for {
		t = strings.TrimLeft(t, " \t\r\n(")
		switch {
		case strings.HasPrefix(t, "--"), strings.HasPrefix(t, "#"):
			_, rest, ok := strings.Cut(t, "\n")
			if !ok {
				return ""
			}
			t = rest
		case strings.HasPrefix(t, "/*"):
			_, rest, ok := strings.Cut(t[2:], "*/")
			if !ok {
				return ""
			}
			t = rest
		default:
			end := strings.IndexFunc(t, func(r rune) bool {
				return !(r >= 'a' && r <= 'z' || r >= 'A' && r <= 'Z')
			})
			if end < 0 {
				end = len(t)
			}
			return strings.ToUpper(t[:end])
		}
	}
}

func returnsRows(text string) bool {
	switch leadingKeyword(text) {
	case "SELECT", "WITH", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "EXISTS", "CHECK":
		return true
	}
	return false
}

func (c *chConn) Execute(ctx context.Context, p wire.ExecuteParams, args []any) (rpc.Cursor, wire.Shape, error) {
	if s := c.settings(p); len(s) > 0 {
		ctx = clickhouse.Context(ctx, clickhouse.WithSettings(s))
	}
	if returnsRows(p.Text) {
		rows, err := c.conn.Query(ctx, p.Text, args...)
		if err != nil {
			return nil, wire.Shape{}, queryError(ctx, err)
		}
		cur, fields := newCursor(rows)
		return cur, wire.Table(fields), nil
	}
	if err := c.conn.Exec(ctx, p.Text, args...); err != nil {
		return nil, wire.Shape{}, queryError(ctx, err)
	}
	return nil, wire.Ack(nil), nil
}
