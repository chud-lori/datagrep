package main

import (
	"context"
	"crypto/tls"
	"errors"
	"net"
	"strconv"
	"testing"
	"time"

	"github.com/chud-lori/datagrep/sidecar/common/secret"
	"github.com/chud-lori/datagrep/sidecar/common/wire"
)

// directTarget is a server the config names; any connection it accepts is a direct dial.
func directTarget(t *testing.T) (int, chan struct{}) {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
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
	return ln.Addr().(*net.TCPAddr).Port, dialled
}

func connectTunnelled(host string, port int, tlsOn bool, dial func(context.Context, string) (net.Conn, error)) error {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	timeout := uint64(1000)
	c, _, err := engine{}.Connect(ctx, wire.ConnectParams{
		Config:           map[string]any{"host": host, "port": float64(port), "user": "root", "tls": tlsOn},
		Secrets:          map[string]secret.Secret{"password": secret.New("tls-secret-55")},
		Tunnel:           true,
		Dial:             dial,
		ConnectTimeoutMs: &timeout,
	})
	if err == nil {
		c.Close()
	}
	return err
}

func TestATunnelThatCannotDialNeverFallsBackToADirectDial(t *testing.T) {
	port, dialled := directTarget(t)
	broken := func(context.Context, string) (net.Conn, error) {
		return nil, errors.New("ssh tunnel: channel open refused")
	}
	for _, dial := range []func(context.Context, string) (net.Conn, error){broken, nil} {
		if err := connectTunnelled("127.0.0.1", port, false, dial); err == nil {
			t.Fatal("connected without the tunnel")
		}
	}
	select {
	case <-dialled:
		t.Fatal("the engine dialled the server directly")
	case <-time.After(300 * time.Millisecond):
	}
}

func TestTLSThroughATunnelVerifiesTheConfiguredHostName(t *testing.T) {
	pool, cert := testCA(t, []string{"etcd.internal"}, nil)
	withRoots(t, pool)
	for _, c := range []struct {
		host       string
		handshaken bool
	}{{"etcd.internal", true}, {"other.internal", false}} {
		shook := make(chan bool, 1)
		port := listen(t, func(conn net.Conn) {
			shook <- tls.Server(conn, &tls.Config{Certificates: []tls.Certificate{cert}}).Handshake() == nil
		})
		asked := make(chan string, 8)
		err := connectTunnelled(c.host, 2379, true, func(ctx context.Context, addr string) (net.Conn, error) {
			select {
			case asked <- addr:
			default:
			}
			return (&net.Dialer{}).DialContext(ctx, "tcp", "127.0.0.1:"+strconv.Itoa(port))
		})
		if err == nil {
			t.Fatal("a TLS listener is not an etcd server")
		}
		select {
		case got := <-asked:
			if got != net.JoinHostPort(c.host, "2379") {
				t.Errorf("dialled %q", got)
			}
		default:
			t.Fatalf("%s: the tunnel was never dialled: %v", c.host, err)
		}
		if got := <-shook; got != c.handshaken {
			t.Errorf("%s: handshake completed %v, want %v (%v)", c.host, got, c.handshaken, err)
		}
		if !c.handshaken {
			wantKind(t, err, wire.KindTLS)
		}
	}
}
