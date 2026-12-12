//go:build unix

package tunnel

import (
	"context"
	"encoding/binary"
	"io"
	"net"
	"os"
	"strings"
	"syscall"
	"testing"
	"time"
)

func unixPair(t *testing.T) (*net.UnixConn, *net.UnixConn) {
	t.Helper()
	fds, err := syscall.Socketpair(syscall.AF_UNIX, syscall.SOCK_STREAM, 0)
	if err != nil {
		t.Fatal(err)
	}
	conns := make([]*net.UnixConn, 2)
	for i, fd := range fds {
		f := os.NewFile(uintptr(fd), "pair")
		c, err := net.FileConn(f)
		f.Close()
		if err != nil {
			t.Fatal(err)
		}
		conns[i] = c.(*net.UnixConn)
	}
	t.Cleanup(func() { conns[0].Close(); conns[1].Close() })
	return conns[0], conns[1]
}

// answer sends one reply: "" passes an echoing socket, anything else refuses.
func answer(t *testing.T, ctl *net.UnixConn, answer string) error {
	frame := []byte{0}
	if answer != "" {
		frame[0] = 1
	}
	frame = binary.BigEndian.AppendUint16(frame, uint16(len(answer)))
	frame = append(frame, answer...)
	var oob []byte
	if answer == "" {
		fds, err := syscall.Socketpair(syscall.AF_UNIX, syscall.SOCK_STREAM, 0)
		if err != nil {
			t.Error(err)
			return err
		}
		far := os.NewFile(uintptr(fds[0]), "far")
		go func() {
			defer far.Close()
			buf := make([]byte, 4)
			if _, err := io.ReadFull(far, buf); err == nil {
				far.Write(buf)
			}
		}()
		oob = syscall.UnixRights(fds[1])
		defer syscall.Close(fds[1])
	}
	_, _, err := ctl.WriteMsgUnix(frame, oob, nil)
	return err
}

// parent answers each dial request with the next of `answers`.
func parent(t *testing.T, ctl *net.UnixConn, answers ...string) {
	go func() {
		for _, a := range answers {
			if _, err := io.ReadFull(ctl, make([]byte, 1)); err != nil {
				return
			}
			if answer(t, ctl, a) != nil {
				return
			}
		}
	}()
}

func TestADialReachesTheFarEndThroughThePassedSocket(t *testing.T) {
	child, ctl := unixPair(t)
	parent(t, ctl, "")
	conn, err := New(child).Dial(context.Background(), "clickhouse.internal:9000")
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if got := conn.RemoteAddr().String(); got != "clickhouse.internal:9000" {
		t.Errorf("RemoteAddr %q", got)
	}
	if _, _, err := net.SplitHostPort(conn.LocalAddr().String()); err != nil {
		t.Errorf("LocalAddr %q is not a host:port", conn.LocalAddr())
	}
	if _, err := conn.Write([]byte("ping")); err != nil {
		t.Fatal(err)
	}
	echo := make([]byte, 4)
	if _, err := io.ReadFull(conn, echo); err != nil || string(echo) != "ping" {
		t.Fatalf("echo %q, %v", echo, err)
	}
}

func TestARefusalCarriesTheReasonAndTheNextDialStillWorks(t *testing.T) {
	child, ctl := unixPair(t)
	parent(t, ctl, "channel open refused by sshd", "")
	d := New(child)
	if _, err := d.Dial(context.Background(), "x:1"); err == nil || !strings.Contains(err.Error(), "refused by sshd") {
		t.Fatalf("got %v", err)
	}
	conn, err := d.Dial(context.Background(), "x:1")
	if err != nil {
		t.Fatal(err)
	}
	conn.Close()
}

func TestALateReplyIsNeverTakenForTheNextDial(t *testing.T) {
	saved := replyTimeout
	replyTimeout = 100 * time.Millisecond
	t.Cleanup(func() { replyTimeout = saved })
	child, ctl := unixPair(t)
	late := make(chan struct{})
	go func() {
		io.ReadFull(ctl, make([]byte, 1))
		<-late
		answer(t, ctl, "")
	}()
	d := New(child)
	if _, err := d.Dial(context.Background(), "x:1"); err == nil {
		t.Fatal("a dial outlived its timeout")
	}
	close(late)
	time.Sleep(50 * time.Millisecond)
	if conn, err := d.Dial(context.Background(), "x:1"); err == nil {
		conn.Close()
		t.Fatal("the next dial took the late reply")
	}
}

func TestAnExpiredContextSendsNoRequest(t *testing.T) {
	child, ctl := unixPair(t)
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	go New(child).Dial(ctx, "x:1")
	ctl.SetReadDeadline(time.Now().Add(200 * time.Millisecond))
	if n, _ := ctl.Read(make([]byte, 1)); n != 0 {
		t.Fatal("a dial on a cancelled context reached the parent")
	}
}

func TestFromEnv(t *testing.T) {
	t.Setenv(EnvFD, "")
	os.Unsetenv(EnvFD)
	if d, err := FromEnv(); d != nil || err != nil {
		t.Fatalf("no variable: %v, %v", d, err)
	}
	for _, bad := range []string{"x", "1", "987654"} {
		t.Setenv(EnvFD, bad)
		if d, err := FromEnv(); d != nil || err == nil {
			t.Errorf("%s=%q: %v, %v", EnvFD, bad, d, err)
		}
	}
}
