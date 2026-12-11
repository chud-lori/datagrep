package main

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"net"
	"os"
	"strconv"
	"strings"
	"sync/atomic"
	"time"
	"unicode/utf8"

	"go.etcd.io/etcd/api/v3/mvccpb"
	"go.etcd.io/etcd/api/v3/v3rpc/rpctypes"
	clientv3 "go.etcd.io/etcd/client/v3"
	"go.uber.org/zap"
	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

const version = "0.5.4"

type engine struct{}

func (engine) Tunnels() {}

// rootCAs nil verifies against the system trust store; tests swap in their own CA.
var rootCAs *x509.CertPool

func (engine) Info() rpc.Info {
	return rpc.Info{
		Engine:   "etcd",
		Version:  version,
		Language: wire.LanguageEtcd,
		Caps:     wire.CapKeyEnumeration,
	}
}

func str(cfg map[string]any, key string) string {
	s, _ := cfg[key].(string)
	return s
}

// tlsConfig verifies the server always; a CA file replaces the system roots, and a client pair is optional.
func tlsConfig(cfg map[string]any, host string) (*tls.Config, error) {
	conf := &tls.Config{MinVersion: tls.VersionTLS12, RootCAs: rootCAs, ServerName: host}
	if path := str(cfg, "tls_ca"); path != "" {
		pem, err := os.ReadFile(path)
		if err != nil {
			return nil, wire.Errorf(wire.KindConfig, "reading the CA file: %v", err).WithCode("tls_ca")
		}
		pool := x509.NewCertPool()
		if !pool.AppendCertsFromPEM(pem) {
			return nil, wire.Errorf(wire.KindConfig, "the CA file holds no PEM certificate").WithCode("tls_ca")
		}
		conf.RootCAs = pool
	}
	cert, key := str(cfg, "tls_cert"), str(cfg, "tls_key")
	if (cert == "") != (key == "") {
		return nil, wire.Errorf(wire.KindConfig, "a client certificate needs its key, and a key its certificate").WithCode("tls_cert")
	}
	if cert != "" {
		pair, err := tls.LoadX509KeyPair(cert, key)
		if err != nil {
			return nil, wire.Errorf(wire.KindConfig, "loading the client certificate: %v", err).WithCode("tls_cert")
		}
		conf.Certificates = []tls.Certificate{pair}
	}
	return conf, nil
}

func (engine) Connect(ctx context.Context, p wire.ConnectParams) (rpc.Conn, wire.Server, error) {
	host, user := str(p.Config, "host"), str(p.Config, "user")
	port := 2379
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
	hasFiles := str(p.Config, "tls_ca") != "" || str(p.Config, "tls_cert") != "" || str(p.Config, "tls_key") != ""
	if hasFiles && !secure {
		return nil, wire.Server{}, wire.Errorf(wire.KindConfig, "TLS files are set but TLS is off; turn TLS on")
	}
	endpoint := "http://" + net.JoinHostPort(host, strconv.Itoa(port))
	timeout := 15 * time.Second
	if p.ConnectTimeoutMs != nil {
		timeout = time.Duration(*p.ConnectTimeoutMs) * time.Millisecond
	}
	conf := clientv3.Config{
		Endpoints:   []string{endpoint},
		DialTimeout: timeout,
		Username:    user,
		Password:    p.Secrets["password"].Reveal(),
		Logger:      zap.NewNop(),
	}
	dial := func(ctx context.Context, addr string) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, "tcp", addr)
	}
	if p.Tunnel {
		if p.Dial == nil {
			return nil, wire.Server{}, wire.Errorf(wire.KindConnect, "SSH tunnel unavailable")
		}
		dial = p.Dial
		conf.DialOptions = []grpc.DialOption{grpc.WithContextDialer(p.Dial)}
	}
	dctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	if secure {
		tc, err := tlsConfig(p.Config, host)
		if err != nil {
			return nil, wire.Server{}, err
		}
		if err := handshake(dctx, dial, net.JoinHostPort(host, strconv.Itoa(port)), tc); err != nil {
			return nil, wire.Server{}, connectError(dctx, err)
		}
		conf.TLS = tc
		endpoint = "https://" + net.JoinHostPort(host, strconv.Itoa(port))
		conf.Endpoints = []string{endpoint}
	}
	cli, err := clientv3.New(conf)
	if err != nil {
		return nil, wire.Server{}, connectError(dctx, err)
	}
	st, err := cli.Status(dctx, endpoint)
	if err != nil {
		cli.Close()
		return nil, wire.Server{}, connectError(dctx, err)
	}
	server := wire.Server{Product: "etcd", Version: st.Version}
	server.Details = append(server.Details, [2]string{"cluster", strconv.FormatUint(st.Header.ClusterId, 16)})
	return &etcdConn{cli: cli, prefix: str(p.Config, "database")}, server, nil
}

// handshake tries TLS once by itself: gRPC retries a failed handshake until the deadline and reports only that.
func handshake(ctx context.Context, dial func(context.Context, string) (net.Conn, error), addr string, conf *tls.Config) error {
	raw, err := dial(ctx, addr)
	if err != nil {
		return err
	}
	defer raw.Close()
	probe := conf.Clone()
	probe.NextProtos = []string{"h2"}
	return tls.Client(raw, probe).HandshakeContext(ctx)
}

func connectError(ctx context.Context, err error) error {
	text := err.Error()
	switch {
	case strings.Contains(text, "tls: "), strings.Contains(text, "x509: "):
		return wire.Errorf(wire.KindTLS, "%v", err)
	case errors.Is(err, rpctypes.ErrAuthFailed), errors.Is(err, rpctypes.ErrGRPCAuthFailed),
		status.Code(err) == codes.Unauthenticated:
		return wire.Errorf(wire.KindAuth, "the server refused the credentials")
	case ctx.Err() != nil || errors.Is(err, context.DeadlineExceeded):
		return wire.Errorf(wire.KindTimeout, "connect timed out: %v", err)
	}
	return wire.Errorf(wire.KindConnect, "%v", err)
}

func queryError(ctx context.Context, err error) error {
	if err == nil {
		return nil
	}
	if ctx.Err() != nil || status.Code(err) == codes.Canceled {
		return wire.Errorf(wire.KindCancelled, "request cancelled")
	}
	var we *wire.Error
	if errors.As(err, &we) {
		return we
	}
	switch status.Code(err) {
	case codes.Unavailable:
		return wire.Errorf(wire.KindConnect, "%v", err)
	case codes.DeadlineExceeded:
		return wire.Errorf(wire.KindTimeout, "%v", err)
	}
	return wire.Errorf(wire.KindQuery, "%s", rpctypes.ErrorDesc(err))
}

type etcdConn struct {
	cli      *clientv3.Client
	prefix   string
	readOnly atomic.Bool
}

func (c *etcdConn) Ping(ctx context.Context) error {
	_, err := c.cli.Status(ctx, c.cli.Endpoints()[0])
	return queryError(ctx, err)
}

func (c *etcdConn) Close() error { return c.cli.Close() }

// etcd has no read-only session, so this engine refuses put and del itself.
func (c *etcdConn) SetReadOnly(_ context.Context, on bool) (string, error) {
	c.readOnly.Store(on)
	if on {
		return wire.EnforcementClient, nil
	}
	return wire.EnforcementNone, nil
}

// rangeEnd is the exclusive end etcd takes, and "" for a single key.
func (r keyRange) rangeEnd() string {
	switch r.end {
	case endPrefix:
		return clientv3.GetPrefixRangeEnd(r.key)
	case endFromKey:
		return "\x00"
	case endBefore:
		return r.before
	}
	return ""
}

// start is where the range begins; etcd reads an empty key with an end as "from the first key".
func (r keyRange) start() string {
	if r.key == "" && r.rangeEnd() != "" {
		return "\x00"
	}
	return r.key
}

func (c *etcdConn) Execute(ctx context.Context, p wire.ExecuteParams, args []any) (rpc.Cursor, wire.Shape, error) {
	if len(args) > 0 {
		return nil, wire.Shape{}, wire.Errorf(wire.KindUnsupported, "parameters; write the key into the command")
	}
	cmds := commands(p.Text)
	if len(cmds) != 1 {
		return nil, wire.Shape{}, wire.Errorf(wire.KindQuery, "run one command at a time, not %d", len(cmds))
	}
	argv, err := tokenize(cmds[0])
	if err != nil || len(argv) == 0 || argv[0].quoted {
		return nil, wire.Shape{}, wire.Errorf(wire.KindQuery, "unreadable command: %v", err)
	}
	readOnly := p.ReadOnlyAssert || c.readOnly.Load()
	switch name := asciiLower(argv[0].value); name {
	case "get":
		r, ok := parseRange(argv[1:], getFlags, getValueFlags)
		if !ok {
			return nil, wire.Shape{}, wire.Errorf(wire.KindQuery, "get takes a key, an optional range end, and --prefix, --from-key, --keys-only, --limit=N or --rev=N")
		}
		page := int64(p.FetchRows)
		if page <= 0 {
			page = 500
		}
		cur := &cursor{kv: c.cli.KV, r: r, next: r.start(), remaining: r.limit, rev: r.rev}
		if err := cur.load(ctx, page); err != nil {
			return nil, wire.Shape{}, err
		}
		return cur, wire.Pairs(), nil
	case "put", "del":
		if readOnly {
			return nil, wire.Shape{}, wire.Errorf(wire.KindQuery, "this connection is read-only; %s was not sent", name)
		}
		var affected uint64
		if name == "put" {
			if len(argv) != 3 || isFlag(argv[1]) {
				return nil, wire.Shape{}, wire.Errorf(wire.KindQuery, "put takes a key and a value")
			}
			if _, err := c.cli.Put(ctx, argv[1].value, argv[2].value); err != nil {
				return nil, wire.Shape{}, queryError(ctx, err)
			}
			affected = 1
		} else {
			r, ok := parseRange(argv[1:], delFlags, nil)
			if !ok {
				return nil, wire.Shape{}, wire.Errorf(wire.KindQuery, "del takes a key, an optional range end, and --prefix or --from-key")
			}
			opts := []clientv3.OpOption{}
			if end := r.rangeEnd(); end != "" {
				opts = append(opts, clientv3.WithRange(end))
			}
			resp, err := c.cli.Delete(ctx, r.start(), opts...)
			if err != nil {
				return nil, wire.Shape{}, queryError(ctx, err)
			}
			affected = uint64(resp.Deleted)
		}
		return nil, wire.Ack(&affected), nil
	default:
		return nil, wire.Shape{}, wire.Errorf(wire.KindUnsupported, "%s; this engine runs get, put and del", name)
	}
}

// cursor pages through a range at one revision, so the listing is one snapshot.
type cursor struct {
	kv        clientv3.KV
	r         keyRange
	next      string
	rev       int64
	remaining int64
	buf       []*mvccpb.KeyValue
	more      bool
}

func (c *cursor) load(ctx context.Context, n int64) error {
	if c.r.limit > 0 {
		n = min(n, c.remaining)
	}
	opts := []clientv3.OpOption{clientv3.WithLimit(n), clientv3.WithSort(clientv3.SortByKey, clientv3.SortAscend)}
	if end := c.r.rangeEnd(); end != "" {
		opts = append(opts, clientv3.WithRange(end))
	}
	if c.rev > 0 {
		opts = append(opts, clientv3.WithRev(c.rev))
	}
	if c.r.keysOnly {
		opts = append(opts, clientv3.WithKeysOnly())
	}
	resp, err := c.kv.Get(ctx, c.next, opts...)
	if err != nil {
		return queryError(ctx, err)
	}
	if c.rev == 0 {
		c.rev = resp.Header.Revision
	}
	c.buf = resp.Kvs
	c.more = resp.More && c.r.rangeEnd() != ""
	if c.r.limit > 0 {
		c.remaining -= int64(len(resp.Kvs))
		c.more = c.more && c.remaining > 0
	}
	if len(resp.Kvs) > 0 {
		c.next = string(resp.Kvs[len(resp.Kvs)-1].Key) + "\x00"
	}
	return nil
}

func text(b []byte) any {
	if utf8.Valid(b) {
		return string(b)
	}
	return wire.Tagged("bytes", wire.EncodeBytes(b))
}

func (c *cursor) Fetch(ctx context.Context, hint wire.FetchParams) ([][]any, bool, error) {
	if len(c.buf) == 0 && c.more {
		if err := c.load(ctx, int64(hint.MaxRows)); err != nil {
			return nil, false, err
		}
	}
	n := min(len(c.buf), int(hint.MaxRows))
	out := make([][]any, n)
	for i, kv := range c.buf[:n] {
		value := text(kv.Value)
		if c.r.keysOnly {
			value = wire.Tagged("absent", nil)
		}
		out[i] = []any{text(kv.Key), value}
	}
	c.buf = c.buf[n:]
	return out, len(c.buf) == 0 && !c.more, nil
}

func (c *cursor) Close() error { return nil }

// Children lists the keys under the profile's prefix, one level, as tables a get opens.
func (c *etcdConn) Children(ctx context.Context, p wire.ChildrenParams) ([]wire.Node, error) {
	if len(p.Path) != 0 {
		return nil, nil
	}
	from := c.prefix
	if p.Prefix != nil {
		from += *p.Prefix
	}
	r := keyRange{key: from, end: endPrefix, keysOnly: true}
	resp, err := c.cli.Get(ctx, r.start(), clientv3.WithRange(r.rangeEnd()), clientv3.WithKeysOnly(),
		clientv3.WithLimit(int64(max(p.Limit, 1))), clientv3.WithSort(clientv3.SortByKey, clientv3.SortAscend))
	if err != nil {
		return nil, queryError(ctx, err)
	}
	nodes := make([]wire.Node, 0, len(resp.Kvs))
	for _, kv := range resp.Kvs {
		nodes = append(nodes, wire.Node{Path: []string{string(kv.Key)}, Kind: wire.KindTable})
	}
	return nodes, nil
}

func (c *etcdConn) Describe(ctx context.Context, path []string) (wire.DescribeReply, error) {
	if len(path) != 1 {
		return wire.DescribeReply{}, wire.Errorf(wire.KindUnsupported, "describe needs a key")
	}
	resp, err := c.cli.Get(ctx, path[0], clientv3.WithKeysOnly())
	if err != nil {
		return wire.DescribeReply{}, queryError(ctx, err)
	}
	if len(resp.Kvs) == 0 {
		return wire.DescribeReply{}, wire.Errorf(wire.KindQuery, "no key %q", path[0])
	}
	kv := resp.Kvs[0]
	itoa := func(n int64) string { return strconv.FormatInt(n, 10) }
	return wire.DescribeReply{
		Node: wire.Node{Path: path, Kind: wire.KindTable},
		Extra: [][2]string{
			{"version", itoa(kv.Version)},
			{"create_revision", itoa(kv.CreateRevision)},
			{"mod_revision", itoa(kv.ModRevision)},
			{"lease", itoa(kv.Lease)},
		},
	}, nil
}
