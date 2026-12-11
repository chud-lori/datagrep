package main

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"database/sql"
	"errors"
	"net"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"sync/atomic"

	"github.com/trinodb/trino-go-client/trino"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

const version = "0.5.4"

type engine struct{}

// rootCAs nil verifies against the system trust store; tests swap in their own CA.
var rootCAs *x509.CertPool

func (engine) Info() rpc.Info {
	return rpc.Info{
		Engine:   "trino",
		Version:  version,
		Language: wire.LanguageTrino,
		// Closing an unfinished result sends a DELETE to the query's nextUri.
		Caps: wire.CapServerCancel | wire.CapSchemaDeclared | wire.CapReadOnlySession | wire.CapPositionalParams,
	}
}

func str(cfg map[string]any, key string) string {
	s, _ := cfg[key].(string)
	return s
}

func (engine) Connect(ctx context.Context, p wire.ConnectParams) (rpc.Conn, wire.Server, error) {
	host, user := str(p.Config, "host"), str(p.Config, "user")
	port := 8080
	if n, ok := p.Config["port"].(float64); ok && n > 0 {
		port = int(n)
	}
	if host == "" || user == "" {
		return nil, wire.Server{}, wire.Errorf(wire.KindConfig, "host and user are required")
	}
	var secure bool
	switch on := p.Config["tls"].(type) {
	case bool:
		secure = on
	case nil:
	default:
		return nil, wire.Server{}, wire.Errorf(wire.KindConfig, "tls must be true or false, not %v", on)
	}
	password := p.Secrets["password"].Reveal()
	// The client would drop the password silently over http, and the server accepts one only over https.
	if password != "" && !secure {
		return nil, wire.Server{}, wire.Errorf(wire.KindConfig, "a Trino password needs TLS; turn TLS on")
	}
	server := url.URL{Scheme: "http", Host: net.JoinHostPort(host, strconv.Itoa(port)), User: url.User(user)}
	transport := http.DefaultTransport.(*http.Transport).Clone()
	transport.Proxy = nil
	if secure {
		// The client itself refuses a nextUri that is not https, so a query never drops to plaintext.
		server.Scheme = "https"
		if password != "" {
			server.User = url.UserPassword(user, password)
		}
		transport.TLSClientConfig = &tls.Config{MinVersion: tls.VersionTLS12, RootCAs: rootCAs}
	}
	source := "datagrep"
	if p.ApplicationName != nil && *p.ApplicationName != "" {
		source = *p.ApplicationName
	}
	connector, err := trino.NewConnector(&trino.Config{
		ServerURI:  server.String(),
		Source:     source,
		Catalog:    str(p.Config, "catalog"),
		Schema:     str(p.Config, "schema"),
		HTTPClient: &http.Client{Transport: transport},
	})
	if err != nil {
		return nil, wire.Server{}, wire.Errorf(wire.KindConfig, "%v", err)
	}
	db := sql.OpenDB(connector)
	db.SetMaxOpenConns(1)
	conn, err := db.Conn(ctx)
	if err == nil {
		err = conn.PingContext(ctx)
	}
	if err != nil {
		db.Close()
		return nil, wire.Server{}, connectError(ctx, err)
	}
	info := wire.Server{Product: "Trino", Version: "unknown"}
	_ = conn.Raw(func(dc any) error {
		if tc, ok := dc.(*trino.Conn); ok {
			if s, err := tc.ServerInfo(ctx); err == nil {
				info.Version = s.NodeVersion
				if s.Environment != "" {
					info.Details = append(info.Details, [2]string{"environment", s.Environment})
				}
			}
		}
		return nil
	})
	return &trinoConn{db: db, conn: conn}, info, nil
}

func connectError(ctx context.Context, err error) error {
	var verify *tls.CertificateVerificationError
	var hostname x509.HostnameError
	var unknown x509.UnknownAuthorityError
	var record tls.RecordHeaderError
	var alert tls.AlertError
	var failed *trino.ErrQueryFailed
	switch {
	case errors.As(err, &verify), errors.As(err, &hostname), errors.As(err, &unknown),
		errors.As(err, &record), errors.As(err, &alert),
		strings.Contains(err.Error(), "server gave HTTP response to HTTPS client"):
		return wire.Errorf(wire.KindTLS, "%v", err)
	case errors.As(err, &failed) && (failed.StatusCode == http.StatusUnauthorized || failed.StatusCode == http.StatusForbidden):
		return wire.Errorf(wire.KindAuth, "the server refused the credentials (%d)", failed.StatusCode)
	case ctx.Err() != nil || errors.Is(err, context.DeadlineExceeded):
		return wire.Errorf(wire.KindTimeout, "connect timed out")
	}
	return wire.Errorf(wire.KindConnect, "%v", err)
}

func queryError(ctx context.Context, err error) error {
	if err == nil {
		return nil
	}
	var te *trino.ErrTrino
	if errors.As(err, &te) {
		if te.ErrorName == "USER_CANCELED" || ctx.Err() != nil {
			return wire.Errorf(wire.KindCancelled, "%s", te.Message)
		}
		return wire.Errorf(wire.KindQuery, "%s", te.Message).WithCode(te.ErrorName)
	}
	if errors.Is(err, trino.ErrQueryCancelled) || ctx.Err() != nil {
		return wire.Errorf(wire.KindCancelled, "query cancelled")
	}
	if errors.Is(err, trino.ErrTransactionInProgress) {
		return wire.Errorf(wire.KindQuery, "close the open result first: read-only runs each statement in its own transaction")
	}
	return err
}

type trinoConn struct {
	db       *sql.DB
	conn     *sql.Conn
	readOnly atomic.Bool
}

func (c *trinoConn) Ping(ctx context.Context) error {
	return queryError(ctx, c.conn.PingContext(ctx))
}

func (c *trinoConn) Close() error {
	c.conn.Close()
	return c.db.Close()
}

// The server enforces read-only: each statement runs in a START TRANSACTION READ ONLY of its own.
func (c *trinoConn) SetReadOnly(_ context.Context, on bool) (string, error) {
	c.readOnly.Store(on)
	return wire.EnforcementServer, nil
}

// trimStatement drops the trailing semicolons the server rejects.
func trimStatement(text string) string {
	return strings.TrimRight(text, " \t\r\n;")
}

type queryer interface {
	QueryContext(ctx context.Context, query string, args ...any) (*sql.Rows, error)
}

func (c *trinoConn) Execute(ctx context.Context, p wire.ExecuteParams, args []any) (rpc.Cursor, wire.Shape, error) {
	var q queryer = c.conn
	var tx *sql.Tx
	if p.ReadOnlyAssert || c.readOnly.Load() {
		var err error
		if tx, err = c.conn.BeginTx(ctx, &sql.TxOptions{ReadOnly: true}); err != nil {
			return nil, wire.Shape{}, queryError(ctx, err)
		}
		q = tx
	}
	rows, err := q.QueryContext(ctx, trimStatement(p.Text), args...)
	if err != nil {
		if tx != nil {
			tx.Rollback()
		}
		return nil, wire.Shape{}, queryError(ctx, err)
	}
	cur, fields, err := newCursor(rows, tx)
	if err == nil && len(fields) == 0 {
		err = cur.drain()
	}
	if err != nil || len(fields) == 0 {
		cur.Close()
		if err != nil {
			return nil, wire.Shape{}, queryError(ctx, err)
		}
		return nil, wire.Ack(nil), nil
	}
	return cur, wire.Table(fields), nil
}
