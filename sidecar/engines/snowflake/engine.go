package main

import (
	"context"
	"crypto/rsa"
	"crypto/tls"
	"crypto/x509"
	"database/sql"
	"encoding/pem"
	"errors"
	"os"
	"strings"
	"sync/atomic"
	"time"

	"github.com/pkg/browser"
	sf "github.com/snowflakedb/gosnowflake/v2"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

const version = "0.5.4"

// The name the engine's TLS settings are registered under with the driver.
const tlsName = "datagrep"

type engine struct{}

// rootCAs nil verifies against the system trust store; tests swap in their own CA.
var rootCAs *x509.CertPool

func init() {
	// The browser helper keeps the os.Stdout it saw at start-up, which is the protocol pipe.
	browser.Stdout, browser.Stderr = os.Stderr, os.Stderr
}

func (engine) Info() rpc.Info {
	return rpc.Info{
		Engine:   "snowflake",
		Version:  version,
		Language: wire.LanguageSnowflake,
		// Cancelling a statement's context sends the server an abort for it.
		Caps: wire.CapServerCancel | wire.CapSchemaDeclared | wire.CapPositionalParams,
	}
}

func str(cfg map[string]any, key string) string {
	s, _ := cfg[key].(string)
	return s
}

// snowflakeConfig never sets Host, Port or Protocol, so the driver always dials https://<account>.snowflakecomputing.com.
func snowflakeConfig(p wire.ConnectParams) (*sf.Config, error) {
	account, user := str(p.Config, "account"), str(p.Config, "user")
	if account == "" || user == "" {
		return nil, wire.Errorf(wire.KindConfig, "account and user are required")
	}
	secret := p.Secrets["password"].Reveal()
	cfg := &sf.Config{
		Account:   account,
		User:      user,
		Database:  str(p.Config, "database"),
		Schema:    str(p.Config, "schema"),
		Warehouse: str(p.Config, "warehouse"),
		Role:      str(p.Config, "role"),
		// Tokens would otherwise be cached in the OS keychain, which a sidecar never touches.
		ClientStoreTemporaryCredential: sf.ConfigBoolFalse,
		ClientRequestMfaToken:          sf.ConfigBoolFalse,
		TLSConfigName:                  tlsName,
		Application:                    "datagrep",
	}
	if p.ApplicationName != nil && *p.ApplicationName != "" {
		cfg.Application = *p.ApplicationName
	}
	if p.ConnectTimeoutMs != nil {
		cfg.LoginTimeout = time.Duration(*p.ConnectTimeoutMs) * time.Millisecond
	}
	switch auth := strings.ToLower(str(p.Config, "authenticator")); auth {
	case "", "snowflake":
		if secret == "" {
			return nil, wire.Errorf(wire.KindConfig, "a password is required; for a key pair set authenticator=snowflake_jwt")
		}
		cfg.Authenticator = sf.AuthTypeSnowflake
		cfg.Password = secret
	case "snowflake_jwt":
		key, err := privateKey(secret)
		if err != nil {
			return nil, err
		}
		cfg.Authenticator = sf.AuthTypeJwt
		cfg.PrivateKey = key
	case "externalbrowser":
		if secret != "" {
			return nil, wire.Errorf(wire.KindConfig, "externalbrowser signs in through the browser and takes no password")
		}
		cfg.Authenticator = sf.AuthTypeExternalBrowser
	default:
		return nil, wire.Errorf(wire.KindConfig, "authenticator %q is not snowflake, snowflake_jwt or externalbrowser", auth)
	}
	if err := sf.RegisterTLSConfig(tlsName, &tls.Config{MinVersion: tls.VersionTLS12, RootCAs: rootCAs}); err != nil {
		return nil, wire.Errorf(wire.KindConfig, "%v", err)
	}
	return cfg, nil
}

// privateKey reads an unencrypted PKCS#8 or PKCS#1 RSA key; its path and bytes never reach an error.
func privateKey(path string) (*rsa.PrivateKey, error) {
	if path == "" {
		return nil, wire.Errorf(wire.KindConfig, "snowflake_jwt needs the private key's path in the password field")
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, wire.Errorf(wire.KindConfig, "could not read the private key file")
	}
	block, _ := pem.Decode(raw)
	if block == nil {
		return nil, wire.Errorf(wire.KindConfig, "the private key file is not PEM")
	}
	if block.Type == "ENCRYPTED PRIVATE KEY" {
		return nil, wire.Errorf(wire.KindConfig, "the private key is encrypted; an unencrypted PKCS#8 key is needed")
	}
	var key any
	if key, err = x509.ParsePKCS8PrivateKey(block.Bytes); err != nil {
		key, err = x509.ParsePKCS1PrivateKey(block.Bytes)
	}
	rsaKey, ok := key.(*rsa.PrivateKey)
	if err != nil || !ok {
		return nil, wire.Errorf(wire.KindConfig, "the private key is not an RSA key")
	}
	return rsaKey, nil
}

func (engine) Connect(ctx context.Context, p wire.ConnectParams) (rpc.Conn, wire.Server, error) {
	cfg, err := snowflakeConfig(p)
	if err != nil {
		return nil, wire.Server{}, err
	}
	// The browser opener looks the system's `open` or `xdg-open` up, and the child gets no PATH.
	if cfg.Authenticator == sf.AuthTypeExternalBrowser && os.Getenv("PATH") == "" {
		os.Setenv("PATH", "/usr/bin:/bin")
	}
	return open(ctx, cfg)
}

func open(ctx context.Context, cfg *sf.Config) (rpc.Conn, wire.Server, error) {
	db := sql.OpenDB(sf.NewConnector(sf.SnowflakeDriver{}, *cfg))
	db.SetMaxOpenConns(1)
	conn, err := db.Conn(ctx)
	if err == nil {
		err = conn.PingContext(ctx)
	}
	if err != nil {
		db.Close()
		return nil, wire.Server{}, connectError(ctx, err)
	}
	info := wire.Server{Product: "Snowflake", Version: "unknown"}
	var v, role, warehouse sql.NullString
	if conn.QueryRowContext(ctx, "SELECT CURRENT_VERSION(), CURRENT_ROLE(), CURRENT_WAREHOUSE()").Scan(&v, &role, &warehouse) == nil {
		info.Version = v.String
		info.Details = append(info.Details, [2]string{"role", role.String}, [2]string{"warehouse", warehouse.String})
	}
	return &sfConn{db: db, conn: conn}, info, nil
}

func connectError(ctx context.Context, err error) error {
	var verify *tls.CertificateVerificationError
	var hostname x509.HostnameError
	var unknown x509.UnknownAuthorityError
	var record tls.RecordHeaderError
	var alert tls.AlertError
	var se *sf.SnowflakeError
	switch {
	case errors.As(err, &verify), errors.As(err, &hostname), errors.As(err, &unknown),
		errors.As(err, &record), errors.As(err, &alert),
		strings.Contains(err.Error(), "server gave HTTP response to HTTPS client"):
		return wire.Errorf(wire.KindTLS, "%v", err)
	case errors.As(err, &se) && authFailure(se.Number):
		return wire.Errorf(wire.KindAuth, "Snowflake refused the credentials (%d)", se.Number)
	case ctx.Err() != nil || errors.Is(err, context.DeadlineExceeded):
		return wire.Errorf(wire.KindTimeout, "connect timed out")
	}
	return wire.Errorf(wire.KindConnect, "%v", err)
}

// Login failures: 390100 is a wrong user or password, 390144 a JWT the server rejects.
func authFailure(number int) bool {
	switch number {
	case 390100, 390144, sf.ErrFailedToAuth, sf.ErrCodeIdpConnectionError:
		return true
	}
	return false
}

func queryError(ctx context.Context, err error) error {
	if err == nil {
		return nil
	}
	if ctx.Err() != nil || errors.Is(err, context.Canceled) {
		return wire.Errorf(wire.KindCancelled, "query cancelled")
	}
	var se *sf.SnowflakeError
	if errors.As(err, &se) {
		e := wire.Errorf(wire.KindQuery, "%s", se.Error())
		if se.SQLState != "" {
			e = e.WithCode(se.SQLState)
		}
		return e
	}
	return err
}

type sfConn struct {
	db       *sql.DB
	conn     *sql.Conn
	readOnly atomic.Bool
	// The enforcement the role probe found, once it has run.
	enforcement atomic.Value
}

func (c *sfConn) Ping(ctx context.Context) error {
	return queryError(ctx, c.conn.PingContext(ctx))
}

func (c *sfConn) Close() error {
	c.conn.Close()
	return c.db.Close()
}

// Snowflake has no read-only session: the sidecar refuses all but reads, and the server too when no role can write.
func (c *sfConn) SetReadOnly(ctx context.Context, on bool) (string, error) {
	c.readOnly.Store(on)
	if !on {
		return wire.EnforcementClient, nil
	}
	if e, ok := c.enforcement.Load().(string); ok {
		return e, nil
	}
	e := wire.EnforcementClient
	if !anyRoleCanWrite(ctx, c.grants) {
		e = wire.EnforcementServer
	}
	c.enforcement.Store(e)
	return e, nil
}

// readsOnly passes the statements that read; every user may still PUT to their own stage or ALTER themselves.
func readsOnly(text string) bool {
	fields := strings.Fields(strings.TrimLeft(text, " \t\r\n("))
	if len(fields) == 0 {
		return false
	}
	switch strings.ToUpper(fields[0]) {
	case "SELECT", "WITH", "SHOW", "DESCRIBE", "DESC", "EXPLAIN":
		return true
	}
	return false
}

// trimStatement drops trailing semicolons, so one statement never counts as two.
func trimStatement(text string) string {
	return strings.TrimRight(text, " \t\r\n;")
}

func (c *sfConn) Execute(ctx context.Context, p wire.ExecuteParams, args []any) (rpc.Cursor, wire.Shape, error) {
	if (p.ReadOnlyAssert || c.readOnly.Load()) && !readsOnly(p.Text) {
		return nil, wire.Shape{}, wire.Errorf(wire.KindQuery,
			"this connection is read-only: only SELECT, SHOW, DESCRIBE and EXPLAIN run")
	}
	rows, err := c.conn.QueryContext(ctx, trimStatement(p.Text), args...)
	if err != nil {
		return nil, wire.Shape{}, queryError(ctx, err)
	}
	cur, fields, err := newCursor(rows)
	if err != nil || len(fields) == 0 {
		cur.Close()
		if err != nil {
			return nil, wire.Shape{}, queryError(ctx, err)
		}
		return nil, wire.Ack(nil), nil
	}
	return cur, wire.Table(fields), nil
}
