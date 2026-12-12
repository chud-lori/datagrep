package main

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"net"
	"net/http"
	"os"
	"strconv"

	"cloud.google.com/go/bigquery"
	"google.golang.org/api/googleapi"
	"google.golang.org/api/iterator"
	"google.golang.org/api/option"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

const version = "0.5.4"

type engine struct{}

func (engine) Info() rpc.Info {
	return rpc.Info{
		Engine:   "bigquery",
		Version:  version,
		Language: wire.LanguageBigquery,
		// A query cancelled while it runs is cancelled as a job on the server.
		Caps: wire.CapServerCancel | wire.CapSchemaDeclared | wire.CapPositionalParams,
	}
}

func str(cfg map[string]any, key string) string {
	s, _ := cfg[key].(string)
	return s
}

type settings struct {
	project, dataset, location string
	maxBytesBilled             int64
}

func parseSettings(p wire.ConnectParams) (settings, error) {
	s := settings{project: str(p.Config, "project"), dataset: str(p.Config, "dataset"), location: str(p.Config, "location")}
	if s.project == "" {
		return s, wire.Errorf(wire.KindConfig, "project is required")
	}
	if raw := str(p.Config, "maximum_bytes_billed"); raw != "" {
		n, err := strconv.ParseInt(raw, 10, 64)
		if err != nil || n <= 0 {
			return s, wire.Errorf(wire.KindConfig, "maximum_bytes_billed must be a positive whole number of bytes")
		}
		s.maxBytesBilled = n
	}
	return s, nil
}

// clientOptions picks the credentials; only a loopback emulator is reached over plain HTTP, and only from a test's env.
func clientOptions(p wire.ConnectParams, emulator string) ([]option.ClientOption, error) {
	if emulator != "" {
		host, _, err := net.SplitHostPort(emulator)
		if ip := net.ParseIP(host); err != nil || (host != "localhost" && (ip == nil || !ip.IsLoopback())) {
			return nil, wire.Errorf(wire.KindConfig, "BIGQUERY_EMULATOR_HOST must be a loopback host:port")
		}
		return []option.ClientOption{option.WithEndpoint("http://" + emulator + "/bigquery/v2/"), option.WithoutAuthentication()}, nil
	}
	// The password field holds a service-account key's path; without one, Application Default Credentials apply.
	path := p.Secrets["password"].Reveal()
	if path == "" {
		return nil, nil
	}
	if _, err := os.Stat(path); err != nil {
		return nil, wire.Errorf(wire.KindConfig, "could not read the service-account key file")
	}
	return []option.ClientOption{option.WithAuthCredentialsFile(option.ServiceAccount, path)}, nil
}

func (engine) Connect(ctx context.Context, p wire.ConnectParams) (rpc.Conn, wire.Server, error) {
	s, err := parseSettings(p)
	if err != nil {
		return nil, wire.Server{}, err
	}
	opts, err := clientOptions(p, os.Getenv("BIGQUERY_EMULATOR_HOST"))
	if err != nil {
		return nil, wire.Server{}, err
	}
	client, err := bigquery.NewClient(ctx, s.project, opts...)
	if err != nil {
		return nil, wire.Server{}, connectError(ctx, err)
	}
	if s.location != "" {
		client.Location = s.location
	}
	c := &bqConn{client: client, settings: s}
	if err := c.Ping(ctx); err != nil {
		client.Close()
		return nil, wire.Server{}, connectError(ctx, err)
	}
	info := wire.Server{Product: "BigQuery", Version: "v2", Details: [][2]string{{"project", s.project}}}
	return c, info, nil
}

func connectError(ctx context.Context, err error) error {
	var verify *tls.CertificateVerificationError
	var hostname x509.HostnameError
	var unknown x509.UnknownAuthorityError
	var gerr *googleapi.Error
	var we *wire.Error
	switch {
	case errors.As(err, &verify), errors.As(err, &hostname), errors.As(err, &unknown):
		return wire.Errorf(wire.KindTLS, "%v", err)
	case errors.As(err, &gerr) && (gerr.Code == http.StatusUnauthorized || gerr.Code == http.StatusForbidden):
		return wire.Errorf(wire.KindAuth, "BigQuery refused the credentials (%d)", gerr.Code)
	case ctx.Err() != nil || errors.Is(err, context.DeadlineExceeded):
		return wire.Errorf(wire.KindTimeout, "connect timed out")
	case errors.As(err, &we):
		return err
	}
	return wire.Errorf(wire.KindConnect, "%v", err)
}

func queryError(ctx context.Context, err error) error {
	if err == nil {
		return nil
	}
	if ctx.Err() != nil || errors.Is(err, context.Canceled) {
		return wire.Errorf(wire.KindCancelled, "query cancelled")
	}
	var gerr *googleapi.Error
	if errors.As(err, &gerr) {
		e := wire.Errorf(wire.KindQuery, "%s", gerr.Message)
		if len(gerr.Errors) > 0 && gerr.Errors[0].Reason != "" {
			e = e.WithCode(gerr.Errors[0].Reason)
		}
		return e
	}
	return wire.Errorf(wire.KindQuery, "%v", err)
}

type bqConn struct {
	client   *bigquery.Client
	settings settings
}

func (c *bqConn) Ping(ctx context.Context) error {
	if c.settings.dataset != "" {
		_, err := c.client.Dataset(c.settings.dataset).Metadata(ctx)
		return queryError(ctx, err)
	}
	_, err := c.client.Datasets(ctx).Next()
	if errors.Is(err, iterator.Done) {
		err = nil
	}
	return queryError(ctx, err)
}

func (c *bqConn) Close() error {
	return c.client.Close()
}

// BigQuery has no read-only session and a dry run enforces nothing, so read-only rests on the parent's gate.
func (c *bqConn) SetReadOnly(context.Context, bool) (string, error) {
	return wire.EnforcementClient, nil
}

func (c *bqConn) Execute(ctx context.Context, p wire.ExecuteParams, args []any) (rpc.Cursor, wire.Shape, error) {
	q := c.client.Query(p.Text)
	q.DefaultProjectID = c.settings.project
	q.DefaultDatasetID = c.settings.dataset
	q.MaxBytesBilled = c.settings.maxBytesBilled
	for _, a := range args {
		if a == nil {
			a = bigquery.NullString{}
		}
		q.Parameters = append(q.Parameters, bigquery.QueryParameter{Value: a})
	}
	job, err := q.Run(ctx)
	if err != nil {
		return nil, wire.Shape{}, queryError(ctx, err)
	}
	it, err := job.Read(ctx)
	if err != nil {
		if ctx.Err() != nil {
			// Read gave up waiting; the job itself is still running until it is told otherwise.
			job.Cancel(context.WithoutCancel(ctx))
		}
		return nil, wire.Shape{}, queryError(ctx, err)
	}
	cur, err := newCursor(it)
	if err != nil {
		return nil, wire.Shape{}, queryError(ctx, err)
	}
	if len(it.Schema) == 0 {
		return nil, wire.Ack(nil), nil
	}
	return cur, wire.Table(fields(it.Schema)), nil
}
