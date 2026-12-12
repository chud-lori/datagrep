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
	"sync"
	"sync/atomic"
	"time"

	gocql "github.com/apache/cassandra-gocql-driver/v2"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

const version = "0.1.0"

// Below about 100 rows a page costs more round trips than it saves memory.
const minPageRows = 100

type engine struct{}

func (engine) Tunnels() {}

// rootCAs nil verifies against the system trust store; tests swap in their own CA.
var rootCAs *x509.CertPool

func (engine) Info() rpc.Info {
	return rpc.Info{
		Engine:   "cassandra",
		Version:  version,
		Language: wire.LanguageCql,
		// The native protocol has no cancel, so a cancel abandons the request on this side.
		Caps: wire.CapSchemaDeclared | wire.CapPositionalParams,
	}
}

func str(cfg map[string]any, key string) string {
	s, _ := cfg[key].(string)
	return s
}

// dialer reaches only the configured address and keeps the typed handshake error the driver would flatten.
type dialer struct {
	addr string
	tls  *tls.Config
	dial func(context.Context, string) (net.Conn, error)
	mu   sync.Mutex
	err  error
}

func (d *dialer) DialHost(ctx context.Context, _ *gocql.HostInfo) (*gocql.DialedHost, error) {
	conn, err := d.dial(ctx, d.addr)
	if err != nil {
		return nil, d.fail(err)
	}
	if d.tls == nil {
		return &gocql.DialedHost{Conn: conn}, nil
	}
	tconn := tls.Client(conn, d.tls)
	if err := tconn.HandshakeContext(ctx); err != nil {
		conn.Close()
		return nil, d.fail(wire.Errorf(wire.KindTLS, "%v", err))
	}
	// Write coalescing needs writev, which a TLS connection does not offer.
	return &gocql.DialedHost{Conn: tconn, DisableCoalesce: true}, nil
}

func (d *dialer) fail(err error) error {
	d.mu.Lock()
	defer d.mu.Unlock()
	d.err = err
	return err
}

func (d *dialer) failure() error {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.err
}

// authenticator tells a refused login apart from the other ways a session fails to start.
type authenticator struct {
	gocql.PasswordAuthenticator
	asked, accepted atomic.Bool
}

func (a *authenticator) Challenge(req []byte) ([]byte, gocql.Authenticator, error) {
	a.asked.Store(true)
	resp, _, err := a.PasswordAuthenticator.Challenge(req)
	return resp, a, err
}

func (a *authenticator) Success(data []byte) error {
	a.accepted.Store(true)
	return nil
}

func (engine) Connect(ctx context.Context, p wire.ConnectParams) (rpc.Conn, wire.Server, error) {
	host, user, keyspace := str(p.Config, "host"), str(p.Config, "user"), str(p.Config, "database")
	port := 9042
	if n, ok := p.Config["port"].(float64); ok && n > 0 {
		port = int(n)
	}
	if host == "" {
		return nil, wire.Server{}, wire.Errorf(wire.KindConfig, "host is required")
	}
	d := &dialer{addr: net.JoinHostPort(host, strconv.Itoa(port)), dial: func(ctx context.Context, addr string) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, "tcp", addr)
	}}
	contact := d.addr
	if p.Tunnel {
		if p.Dial == nil {
			return nil, wire.Server{}, wire.Errorf(wire.KindConnect, "SSH tunnel unavailable")
		}
		d.dial = p.Dial
		// The host may resolve only beyond the tunnel, so gocql gets a literal it need not look up; DialHost ignores it.
		contact = net.JoinHostPort("127.0.0.1", strconv.Itoa(port))
	}
	switch on := p.Config["tls"].(type) {
	case bool:
		if on {
			d.tls = &tls.Config{ServerName: host, MinVersion: tls.VersionTLS12, RootCAs: rootCAs}
		}
	case nil:
	default:
		return nil, wire.Server{}, wire.Errorf(wire.KindConfig, "tls must be true or false, not %v", on)
	}
	auth := &authenticator{PasswordAuthenticator: gocql.PasswordAuthenticator{
		Username: user,
		Password: p.Secrets["password"].Reveal(),
	}}
	cluster := gocql.NewCluster(contact)
	cluster.Keyspace = keyspace
	cluster.Authenticator = auth
	cluster.HostDialer = d
	cluster.NumConns = 1
	// One desktop client talks to the node it was pointed at; peers' addresses are often unreachable from it.
	cluster.DisableInitialHostLookup = true
	cluster.Events.DisableNodeStatusEvents = true
	cluster.Events.DisableTopologyEvents = true
	cluster.Events.DisableSchemaEvents = true
	cluster.Metadata.CacheMode = gocql.Disabled
	if deadline, ok := ctx.Deadline(); ok {
		cluster.ConnectTimeout = time.Until(deadline)
	}
	session, err := cluster.CreateSession()
	if err != nil {
		return nil, wire.Server{}, connectError(err, d, auth)
	}
	server := wire.Server{Product: "Cassandra", Version: "unknown"}
	var release, name string
	if err := session.Query("SELECT release_version, cluster_name FROM system.local").WithContext(ctx).Scan(&release, &name); err == nil {
		server.Version = release
		server.Details = append(server.Details, [2]string{"cluster", name})
	}
	return &cassConn{session: session, user: user}, server, nil
}

func connectError(err error, d *dialer, auth *authenticator) error {
	if failed := d.failure(); failed != nil {
		var we *wire.Error
		switch {
		case errors.As(failed, &we):
			return we
		case errors.Is(failed, context.DeadlineExceeded):
			return wire.Errorf(wire.KindTimeout, "connect timed out")
		}
		return wire.Errorf(wire.KindConnect, "%v", failed)
	}
	if auth.asked.Load() && !auth.accepted.Load() {
		return wire.Errorf(wire.KindAuth, "%v", err)
	}
	return wire.Errorf(wire.KindConnect, "%v", err)
}

// queryError maps Cassandra's error codes onto the parent's error kinds.
func queryError(ctx context.Context, err error) error {
	if err == nil {
		return nil
	}
	if ctx.Err() != nil {
		return wire.Errorf(wire.KindCancelled, "%v", ctx.Err())
	}
	var re gocql.RequestError
	if errors.As(err, &re) {
		kind := wire.KindQuery
		switch re.Code() {
		case gocql.ErrCodeReadTimeout, gocql.ErrCodeWriteTimeout:
			kind = wire.KindTimeout
		case gocql.ErrCodeAlreadyExists, gocql.ErrCodeCASWriteUnknown:
			kind = wire.KindConflict
		case gocql.ErrCodeUnavailable, gocql.ErrCodeOverloaded:
			kind = wire.KindResource
		}
		return wire.Errorf(kind, "%s", re.Message()).WithCode(fmt.Sprintf("0x%04x", re.Code()))
	}
	return wire.Errorf(wire.KindQuery, "%v", err)
}

type cassConn struct {
	session  *gocql.Session
	user     string
	readOnly atomic.Bool
	// The role probe runs once per connection: "server" or "client".
	enforcement atomic.Value
}

func (c *cassConn) Ping(ctx context.Context) error {
	var key string
	return queryError(ctx, c.session.Query("SELECT key FROM system.local").WithContext(ctx).Scan(&key))
}

func (c *cassConn) Close() error {
	c.session.Close()
	return nil
}

// The sidecar refuses anything but a read while read-only is on; the server also does when the role cannot write.
func (c *cassConn) SetReadOnly(ctx context.Context, on bool) (string, error) {
	c.readOnly.Store(on)
	if !on {
		return wire.EnforcementClient, nil
	}
	if e, ok := c.enforcement.Load().(string); ok {
		return e, nil
	}
	e := wire.EnforcementClient
	if !c.roleCanWrite(ctx) {
		e = wire.EnforcementServer
	}
	c.enforcement.Store(e)
	return e, nil
}

// Permissions that let a role change data, schema or grants.
var writePermissions = map[string]bool{"CREATE": true, "ALTER": true, "DROP": true, "MODIFY": true, "AUTHORIZE": true}

// roleCanWrite fails closed: any doubt, including an authorizer that lists nothing, means the role can write.
func (c *cassConn) roleCanWrite(ctx context.Context) bool {
	if c.user == "" {
		return true
	}
	role := "'" + strings.ReplaceAll(c.user, "'", "''") + "'"
	iter := c.session.Query("LIST ROLES OF " + role).WithContext(ctx).Iter()
	row := map[string]any{}
	for iter.MapScan(row) {
		if super, _ := row["super"].(bool); super {
			iter.Close()
			return true
		}
		row = map[string]any{}
	}
	if iter.Close() != nil {
		return true
	}
	iter = c.session.Query("LIST ALL PERMISSIONS OF " + role).WithContext(ctx).Iter()
	row = map[string]any{}
	for iter.MapScan(row) {
		if perm, _ := row["permission"].(string); writePermissions[strings.ToUpper(perm)] {
			iter.Close()
			return true
		}
		row = map[string]any{}
	}
	return iter.Close() != nil
}

// leadingKeyword skips comments to the first word.
func leadingKeyword(text string) string {
	t := text
	for {
		t = strings.TrimLeft(t, " \t\r\n")
		switch {
		case strings.HasPrefix(t, "--"), strings.HasPrefix(t, "//"):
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

// A CQL SELECT or DESCRIBE cannot write: there is no SELECT INTO, and functions cannot reach storage.
func readsOnly(text string) bool {
	switch leadingKeyword(text) {
	case "SELECT", "DESCRIBE", "DESC":
		return true
	}
	return false
}

func (c *cassConn) ResumesCursors() {}

func (c *cassConn) Execute(ctx context.Context, p wire.ExecuteParams, args []any) (rpc.Cursor, wire.Shape, error) {
	if (p.ReadOnlyAssert || c.readOnly.Load()) && !readsOnly(p.Text) {
		return nil, wire.Shape{}, wire.Errorf(wire.KindQuery,
			"this connection is read-only: only SELECT and DESCRIBE run")
	}
	pageRows, skip, state := max(int(p.FetchRows), minPageRows), 0, []byte(nil)
	if len(p.Resume) > 0 {
		var err error
		if pageRows, skip, state, err = decodeResume(p.Resume); err != nil {
			return nil, wire.Shape{}, err
		}
	}
	cur := &cursor{session: c.session, text: p.Text, args: args, pageRows: pageRows}
	if err := cur.page(ctx, state); err != nil {
		return nil, wire.Shape{}, err
	}
	if len(cur.cols) == 0 {
		return nil, wire.Ack(nil), cur.Close()
	}
	if err := cur.skip(ctx, skip); err != nil {
		cur.Close()
		return nil, wire.Shape{}, err
	}
	return cur, wire.Table(cur.fields()), nil
}
