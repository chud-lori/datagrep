package main

import (
	"bytes"
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"errors"
	"math/big"
	"net"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/chud-lori/datagrep/sidecar/common/rpc"
	"github.com/chud-lori/datagrep/sidecar/common/secret"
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
		Subject:      pkix.Name{CommonName: "etcd"},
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

// listen serves one connection with serve and reports the port.
func listen(t *testing.T, serve func(net.Conn)) int {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	go func() {
		c, err := ln.Accept()
		if err != nil {
			return
		}
		defer c.Close()
		serve(c)
	}()
	return ln.Addr().(*net.TCPAddr).Port
}

func connectTLS(t *testing.T, host string, port int, tlsValue any) (rpc.Conn, error) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	c, _, err := engine{}.Connect(ctx, wire.ConnectParams{
		Config:  map[string]any{"host": host, "port": float64(port), "user": "root", "tls": tlsValue},
		Secrets: map[string]secret.Secret{"password": secret.New("tls-secret-55")},
	})
	return c, err
}

func refusedTLS(t *testing.T, host string, port int, tlsValue any) error {
	t.Helper()
	c, err := connectTLS(t, host, port, tlsValue)
	if err == nil {
		c.Close()
	}
	return err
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

func withRoots(t *testing.T, pool *x509.CertPool) {
	saved := rootCAs
	rootCAs = pool
	t.Cleanup(func() { rootCAs = saved })
}

func TestTLSRefusesACertificateNoTrustedCASigned(t *testing.T) {
	_, cert := testCA(t, []string{"localhost"}, []net.IP{net.IPv4(127, 0, 0, 1)})
	port := listen(t, func(c net.Conn) {
		_ = tls.Server(c, &tls.Config{Certificates: []tls.Certificate{cert}}).Handshake()
	})
	wantKind(t, refusedTLS(t, "127.0.0.1", port, true), wire.KindTLS)
}

func TestTLSChecksTheHostName(t *testing.T) {
	pool, cert := testCA(t, []string{"etcd.internal"}, nil)
	withRoots(t, pool)
	port := listen(t, func(c net.Conn) {
		_ = tls.Server(c, &tls.Config{Certificates: []tls.Certificate{cert}}).Handshake()
	})
	wantKind(t, refusedTLS(t, "127.0.0.1", port, true), wire.KindTLS)
}

// A plaintext server must see a TLS handshake, never the HTTP/2 preface or the credentials.
func TestTLSNeverFallsBackToPlaintext(t *testing.T) {
	got := make(chan []byte, 1)
	port := listen(t, func(c net.Conn) {
		buf := make([]byte, 4096)
		_ = c.SetReadDeadline(time.Now().Add(3 * time.Second))
		n, _ := c.Read(buf)
		got <- buf[:n]
		_, _ = c.Write([]byte("HTTP/1.1 400 Bad Request\r\n\r\n"))
	})
	wantKind(t, refusedTLS(t, "127.0.0.1", port, true), wire.KindTLS)
	first := <-got
	if len(first) == 0 || first[0] != 0x16 {
		t.Fatalf("the first bytes on the wire were not a TLS handshake: %q", first)
	}
	if bytes.Contains(first, []byte("PRI * HTTP/2")) || bytes.Contains(first, []byte("tls-secret-55")) {
		t.Fatalf("the request went out in plaintext: %q", first)
	}
}

func TestTLSMustBeABoolean(t *testing.T) {
	wantKind(t, refusedTLS(t, "127.0.0.1", 1, "true"), wire.KindConfig)
}

// Live TLS check: DATAGREP_ETCD_TLS="host:port user password ca.pem client.pem client.key".
func TestLiveTLSWithAClientCertificate(t *testing.T) {
	spec := strings.Fields(os.Getenv("DATAGREP_ETCD_TLS"))
	if len(spec) != 6 {
		t.Skip("DATAGREP_ETCD_TLS not set")
	}
	host, portText, _ := net.SplitHostPort(spec[0])
	port, _ := net.LookupPort("tcp", portText)
	connect := func(password string, files map[string]any) (rpc.Conn, error) {
		cfg := map[string]any{"host": host, "port": float64(port), "user": spec[1], "tls": true}
		for k, v := range files {
			cfg[k] = v
		}
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		c, _, err := engine{}.Connect(ctx, wire.ConnectParams{Config: cfg, Secrets: map[string]secret.Secret{"password": secret.New(password)}})
		return c, err
	}
	pair := map[string]any{"tls_ca": spec[3], "tls_cert": spec[4], "tls_key": spec[5]}
	// The system trust store does not hold the test CA.
	_, err := connect(spec[2], map[string]any{"tls_cert": spec[4], "tls_key": spec[5]})
	wantKind(t, err, wire.KindTLS)
	// The server asks for a client certificate.
	if _, err := connect(spec[2], map[string]any{"tls_ca": spec[3]}); err == nil {
		t.Fatal("connected without the client certificate the server requires")
	}
	c, err := connect(spec[2], pair)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	if rows, _ := run(t, c, "get dg/tls/none", 10); len(rows) != 0 {
		t.Fatalf("got %s", jsonOf(rows))
	}
	_, err = connect("tls-secret-55", pair)
	wantKind(t, err, wire.KindAuth)
}
