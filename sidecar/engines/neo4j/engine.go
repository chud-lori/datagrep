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

	"github.com/neo4j/neo4j-go-driver/v5/neo4j"
	"github.com/neo4j/neo4j-go-driver/v5/neo4j/config"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

const version = "0.5.4"

type engine struct{}

// rootCAs nil verifies against the system trust store; tests swap in their own CA.
var rootCAs *x509.CertPool

func (engine) Info() rpc.Info {
	return rpc.Info{
		Engine:   "neo4j",
		Version:  version,
		Language: wire.LanguageCypher,
		// A cancelled context drops the Bolt connection, and the server ends the transaction with it.
		Caps: wire.CapServerCancel | wire.CapReadOnlySession,
	}
}

func str(cfg map[string]any, key string) string {
	s, _ := cfg[key].(string)
	return s
}

func (engine) Connect(ctx context.Context, p wire.ConnectParams) (rpc.Conn, wire.Server, error) {
	host, user := str(p.Config, "host"), str(p.Config, "user")
	port := 7687
	if n, ok := p.Config["port"].(float64); ok && n > 0 {
		port = int(n)
	}
	if host == "" {
		return nil, wire.Server{}, wire.Errorf(wire.KindConfig, "host is required")
	}
	var secure bool
	switch on := p.Config["tls"].(type) {
	case bool:
		secure = on
	case nil:
	default:
		return nil, wire.Server{}, wire.Errorf(wire.KindConfig, "tls must be true or false, not %v", on)
	}
	// Direct Bolt to the host given: routing could hand out addresses the user never named.
	scheme := "bolt"
	if secure {
		scheme = "bolt+s"
	}
	target := scheme + "://" + net.JoinHostPort(host, strconv.Itoa(port))
	token := neo4j.NoAuth()
	if user != "" {
		token = neo4j.BasicAuth(user, p.Secrets["password"].Reveal(), "")
	}
	driver, err := neo4j.NewDriverWithContext(target, token, func(c *config.Config) {
		if secure {
			c.TlsConfig = &tls.Config{MinVersion: tls.VersionTLS12, RootCAs: rootCAs}
		}
		c.MaxConnectionPoolSize = 8
		c.UserAgent = "datagrep/" + version
		if p.ConnectTimeoutMs != nil {
			c.SocketConnectTimeout = time.Duration(*p.ConnectTimeoutMs) * time.Millisecond
		}
	})
	if err != nil {
		return nil, wire.Server{}, wire.Errorf(wire.KindConfig, "%v", err)
	}
	info, err := driver.GetServerInfo(ctx)
	if err != nil {
		driver.Close(context.Background())
		return nil, wire.Server{}, connectError(ctx, err, secure)
	}
	server := wire.Server{Product: "Neo4j", Version: strings.TrimPrefix(info.Agent(), "Neo4j/")}
	bolt := info.ProtocolVersion()
	server.Details = append(server.Details, [2]string{"bolt", fmt.Sprintf("%d.%d", bolt.Major, bolt.Minor)})
	return &neoConn{driver: driver, database: str(p.Config, "database")}, server, nil
}

// inner digs the cause out of the driver's connectivity wrapper, which does not unwrap.
func inner(err error) error {
	var ce *neo4j.ConnectivityError
	for errors.As(err, &ce) && ce.Inner != nil {
		err = ce.Inner
	}
	return err
}

// The driver wraps every handshake failure in an internal TlsError that does not unwrap; its name is the signal.
func connectError(ctx context.Context, err error, secure bool) error {
	cause := inner(err)
	handshake := strings.HasSuffix(fmt.Sprintf("%T", cause), ".TlsError") ||
		strings.Contains(cause.Error(), "check that TLS is enabled")
	var verify *tls.CertificateVerificationError
	var hostname x509.HostnameError
	var unknown x509.UnknownAuthorityError
	var record tls.RecordHeaderError
	var alert tls.AlertError
	var neoErr *neo4j.Neo4jError
	switch {
	case errors.As(cause, &verify), errors.As(cause, &hostname), errors.As(cause, &unknown),
		errors.As(cause, &record), errors.As(cause, &alert),
		strings.Contains(cause.Error(), "tls: "), strings.Contains(cause.Error(), "x509: "), secure && handshake:
		return wire.Errorf(wire.KindTLS, "%v", cause)
	case errors.As(cause, &neoErr) && strings.HasPrefix(neoErr.Code, "Neo.ClientError.Security."):
		return wire.Errorf(wire.KindAuth, "%s", neoErr.Msg).WithCode(neoErr.Code)
	case ctx.Err() != nil || errors.Is(cause, context.DeadlineExceeded):
		return wire.Errorf(wire.KindTimeout, "connect timed out")
	}
	return wire.Errorf(wire.KindConnect, "%v", cause)
}

func queryError(ctx context.Context, err error) error {
	if err == nil {
		return nil
	}
	if ctx.Err() != nil {
		return wire.Errorf(wire.KindCancelled, "query cancelled")
	}
	var neoErr *neo4j.Neo4jError
	if errors.As(err, &neoErr) {
		if neoErr.Code == "Neo.TransientError.Transaction.Terminated" || neoErr.Code == "Neo.ClientError.Transaction.Terminated" {
			return wire.Errorf(wire.KindCancelled, "%s", neoErr.Msg).WithCode(neoErr.Code)
		}
		return wire.Errorf(wire.KindQuery, "%s", neoErr.Msg).WithCode(neoErr.Code)
	}
	var we *wire.Error
	if errors.As(err, &we) {
		return we
	}
	return wire.Errorf(wire.KindConnect, "%v", inner(err))
}

type neoConn struct {
	driver   neo4j.DriverWithContext
	database string
	readOnly atomic.Bool
}

func (c *neoConn) Ping(ctx context.Context) error {
	return queryError(ctx, c.driver.VerifyConnectivity(ctx))
}

func (c *neoConn) Close() error {
	return c.driver.Close(context.Background())
}

// The server refuses writes in a read access mode transaction, auto-commit ones included.
func (c *neoConn) SetReadOnly(_ context.Context, on bool) (string, error) {
	c.readOnly.Store(on)
	return wire.EnforcementServer, nil
}

func (c *neoConn) session(ctx context.Context, read bool, fetch int) neo4j.SessionWithContext {
	mode := neo4j.AccessModeWrite
	if read {
		mode = neo4j.AccessModeRead
	}
	return c.driver.NewSession(ctx, neo4j.SessionConfig{AccessMode: mode, DatabaseName: c.database, FetchSize: fetch})
}

// trimStatement drops the trailing semicolons the server rejects.
func trimStatement(text string) string {
	return strings.TrimRight(text, " \t\r\n;")
}

func (c *neoConn) Execute(ctx context.Context, p wire.ExecuteParams, args []any) (rpc.Cursor, wire.Shape, error) {
	if len(args) > 0 {
		return nil, wire.Shape{}, wire.Errorf(wire.KindUnsupported, "positional parameters; Cypher takes $name parameters")
	}
	fetch := 1000
	if p.FetchRows > 0 {
		fetch = int(p.FetchRows)
	}
	session := c.session(ctx, p.ReadOnlyAssert || c.readOnly.Load(), fetch)
	result, err := session.Run(ctx, trimStatement(p.Text), nil)
	if err != nil {
		session.Close(context.Background())
		return nil, wire.Shape{}, queryError(ctx, err)
	}
	keys, err := result.Keys()
	if err == nil && len(keys) == 0 {
		_, err = result.Consume(ctx)
	}
	if err != nil || len(keys) == 0 {
		session.Close(context.Background())
		if err != nil {
			return nil, wire.Shape{}, queryError(ctx, err)
		}
		return nil, wire.Ack(nil), nil
	}
	var first *neo4j.Record
	if !result.PeekRecord(ctx, &first) {
		if err := result.Err(); err != nil {
			session.Close(context.Background())
			return nil, wire.Shape{}, queryError(ctx, err)
		}
	}
	cur := &cursor{session: session, result: result}
	if first != nil && graphShaped(first.Values) {
		cur.graph = &graphState{nodes: map[string]bool{}, edges: map[string]bool{}}
		return cur, wire.Graph(), nil
	}
	fields := make([]wire.Field, len(keys))
	cur.types = make([]string, len(keys))
	for i, k := range keys {
		cur.types[i] = wire.Unknown
		if first != nil {
			cur.types[i] = logicalOf(first.Values[i])
		}
		fields[i] = wire.Field{Name: k, Logical: cur.types[i], Nullable: true}
	}
	return cur, wire.Table(fields), nil
}
