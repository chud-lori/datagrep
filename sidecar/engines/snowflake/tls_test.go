package main

import (
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/json"
	"errors"
	"io"
	"math/big"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

// testCA issues one server certificate for the given names, signed by a CA it also returns.
func testCA(t *testing.T, dnsNames []string, ips []net.IP) (*x509.CertPool, tls.Certificate) {
	t.Helper()
	key := func() *ecdsa.PrivateKey {
		k, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
		if err != nil {
			t.Fatal(err)
		}
		return k
	}
	caKey, leafKey := key(), key()
	now := time.Now()
	caTmpl := &x509.Certificate{
		SerialNumber:          big.NewInt(1),
		Subject:               pkix.Name{CommonName: "datagrep test CA"},
		NotBefore:             now.Add(-time.Hour),
		NotAfter:              now.Add(time.Hour),
		IsCA:                  true,
		KeyUsage:              x509.KeyUsageCertSign,
		BasicConstraintsValid: true,
	}
	caDER, err := x509.CreateCertificate(rand.Reader, caTmpl, caTmpl, &caKey.PublicKey, caKey)
	if err != nil {
		t.Fatal(err)
	}
	ca, _ := x509.ParseCertificate(caDER)
	leafDER, err := x509.CreateCertificate(rand.Reader, &x509.Certificate{
		SerialNumber: big.NewInt(2),
		Subject:      pkix.Name{CommonName: "snowflake"},
		NotBefore:    now.Add(-time.Hour),
		NotAfter:     now.Add(time.Hour),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		ExtKeyUsage:  []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		DNSNames:     dnsNames,
		IPAddresses:  ips,
	}, ca, &leafKey.PublicKey, caKey)
	if err != nil {
		t.Fatal(err)
	}
	pool := x509.NewCertPool()
	pool.AddCert(ca)
	return pool, tls.Certificate{Certificate: [][]byte{leafDER}, PrivateKey: leafKey}
}

func withRoots(t *testing.T, pool *x509.CertPool) {
	saved := rootCAs
	rootCAs = pool
	t.Cleanup(func() { rootCAs = saved })
}

// fake answers the login and query endpoints the driver calls, and records each login body.
type fake struct {
	mu     sync.Mutex
	logins []string
}

func (f *fake) handler() http.Handler {
	reply := func(w http.ResponseWriter, data any) {
		json.NewEncoder(w).Encode(map[string]any{"data": data, "success": true, "code": nil, "message": nil})
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/session/v1/login-request", func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		f.mu.Lock()
		f.logins = append(f.logins, string(body))
		f.mu.Unlock()
		reply(w, map[string]any{
			"token": "session token", "masterToken": "master token", "validityInSeconds": 3600,
			"masterValidityInSeconds": 14400, "serverVersion": "9.1.0", "sessionId": 1,
			"sessionInfo": map[string]any{"databaseName": "ANALYTICS", "schemaName": "PUBLIC", "warehouseName": "WH", "roleName": "ANALYST"},
		})
	})
	mux.HandleFunc("/queries/v1/query-request", func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != `Snowflake Token="session token"` {
			http.Error(w, "no session", http.StatusUnauthorized)
			return
		}
		reply(w, map[string]any{
			"rowtype": []map[string]any{{"name": "N", "type": "fixed", "scale": 0, "precision": 1, "nullable": false}},
			"rowset":  [][]string{{"1"}}, "total": 1, "returned": 1, "queryId": "01-fake",
			"queryResultFormat": "json", "statementTypeId": 4096,
		})
	})
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) { reply(w, map[string]any{}) })
	return mux
}

// dial connects the engine's own config to a local server, which only a test can point it at.
func dial(t *testing.T, host string, port int) (rpc.Conn, error) {
	t.Helper()
	timeout := uint64(3000)
	p := params("", "tls-secret-55")
	p.ConnectTimeoutMs = &timeout
	cfg, err := snowflakeConfig(p)
	if err != nil {
		t.Fatal(err)
	}
	cfg.Host, cfg.Port = host, port
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	c, _, err := open(ctx, cfg)
	return c, err
}

func wantKind(t *testing.T, err error, kind string) {
	t.Helper()
	var we *wire.Error
	if !errors.As(err, &we) || we.Kind != kind {
		t.Fatalf("want a %s error, got %v", kind, err)
	}
	if strings.Contains(err.Error(), "tls-secret-55") {
		t.Fatalf("password in error: %v", err)
	}
}

func serveTLS(t *testing.T, f *fake, cert tls.Certificate) int {
	t.Helper()
	srv := httptest.NewUnstartedServer(f.handler())
	srv.TLS = &tls.Config{Certificates: []tls.Certificate{cert}}
	srv.StartTLS()
	t.Cleanup(srv.Close)
	return srv.Listener.Addr().(*net.TCPAddr).Port
}

func TestTLSRefusesACertificateNoTrustedCASigned(t *testing.T) {
	_, cert := testCA(t, []string{"localhost"}, []net.IP{net.IPv4(127, 0, 0, 1)})
	f := &fake{}
	_, err := dial(t, "localhost", serveTLS(t, f, cert))
	wantKind(t, err, wire.KindTLS)
	if len(f.logins) != 0 {
		t.Fatal("the login reached a server whose certificate failed")
	}
}

func TestTLSChecksTheHostName(t *testing.T) {
	pool, cert := testCA(t, []string{"elsewhere.example"}, nil)
	withRoots(t, pool)
	f := &fake{}
	_, err := dial(t, "localhost", serveTLS(t, f, cert))
	wantKind(t, err, wire.KindTLS)
	if len(f.logins) != 0 {
		t.Fatal("the login reached a server with another host's certificate")
	}
}

func TestTLSNeverFallsBackToPlaintext(t *testing.T) {
	f := &fake{}
	srv := httptest.NewServer(f.handler())
	t.Cleanup(srv.Close)
	_, err := dial(t, "localhost", srv.Listener.Addr().(*net.TCPAddr).Port)
	wantKind(t, err, wire.KindTLS)
	if len(f.logins) != 0 {
		t.Fatal("the login was sent in plaintext")
	}
}

func TestAVerifiedServerGetsTheLoginAndAnswersAQuery(t *testing.T) {
	pool, cert := testCA(t, []string{"localhost"}, []net.IP{net.IPv4(127, 0, 0, 1)})
	withRoots(t, pool)
	f := &fake{}
	c, err := dial(t, "localhost", serveTLS(t, f, cert))
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	if len(f.logins) != 1 || !strings.Contains(f.logins[0], `"PASSWORD":"`+"tls-secret-"+"55"+`"`) || !strings.Contains(f.logins[0], `"ACCOUNT_NAME":"myorg-acct"`) {
		t.Fatalf("login bodies %v", f.logins)
	}
	cur, shape, err := c.Execute(context.Background(), wire.ExecuteParams{Text: "SELECT 1 AS n;"}, nil)
	if err != nil {
		t.Fatal(err)
	}
	rows, done, err := cur.Fetch(context.Background(), wire.FetchParams{MaxRows: 10, MaxBytes: 1 << 20})
	cur.Close()
	got, _ := json.Marshal(rows)
	if err != nil || !done || string(got) != `[[1]]` || shape.Fields[0].Logical != wire.I64 {
		t.Fatalf("rows %s done %v err %v shape %+v", got, done, err, shape.Fields)
	}
}
