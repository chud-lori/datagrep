//go:build unix

// Package tunnel dials through sockets the parent opens over SSH and passes over an inherited control socket.
package tunnel

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"strconv"
	"sync"
	"syscall"
	"time"
)

// EnvFD names the inherited control socket's descriptor.
const EnvFD = "DATAGREP_TUNNEL_FD"

const statusOK = 0

// The parent gives up on a channel after 30 s; past this the exchange is lost. Tests shorten it.
var replyTimeout = 45 * time.Second

type Dialer struct {
	mu     sync.Mutex
	ctl    *net.UnixConn
	broken error
}

func New(ctl *net.UnixConn) *Dialer { return &Dialer{ctl: ctl} }

// FromEnv returns nil when the parent passed no control socket.
func FromEnv() (*Dialer, error) {
	v, ok := os.LookupEnv(EnvFD)
	if !ok {
		return nil, nil
	}
	os.Unsetenv(EnvFD)
	fd, err := strconv.Atoi(v)
	if err != nil || fd < 3 {
		return nil, fmt.Errorf("%s=%q is not a descriptor", EnvFD, v)
	}
	f := os.NewFile(uintptr(fd), "tunnel-control")
	c, err := net.FileConn(f)
	f.Close()
	if err != nil {
		return nil, fmt.Errorf("the tunnel control descriptor: %w", err)
	}
	uc, ok := c.(*net.UnixConn)
	if !ok {
		c.Close()
		return nil, errors.New("the tunnel control descriptor is not a Unix socket")
	}
	return New(uc), nil
}

// Dial returns a connection to the profile's server through its SSH tunnel; addr only labels it.
// One exchange runs at a time and always completes, so a reply never lands on the wrong request.
func (d *Dialer) Dial(ctx context.Context, addr string) (net.Conn, error) {
	d.mu.Lock()
	defer d.mu.Unlock()
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if d.broken != nil {
		return nil, d.broken
	}
	fd, err := d.exchange()
	if err != nil {
		var refused refusal
		if errors.As(err, &refused) {
			return nil, err
		}
		d.broken = fmt.Errorf("ssh tunnel: control channel lost: %w", err)
		d.ctl.Close()
		return nil, d.broken
	}
	f := os.NewFile(uintptr(fd), "ssh-tunnel")
	conn, err := net.FileConn(f)
	f.Close()
	if err != nil {
		return nil, fmt.Errorf("ssh tunnel: %w", err)
	}
	if err := ctx.Err(); err != nil {
		conn.Close()
		return nil, err
	}
	return &tunnelConn{Conn: conn, remote: tunnelAddr(addr)}, nil
}

type refusal string

func (r refusal) Error() string { return "ssh tunnel: " + string(r) }

func (d *Dialer) exchange() (int, error) {
	if err := d.ctl.SetDeadline(time.Now().Add(replyTimeout)); err != nil {
		return -1, err
	}
	if _, err := d.ctl.Write([]byte{'d'}); err != nil {
		return -1, err
	}
	head := make([]byte, 3)
	oob := make([]byte, syscall.CmsgSpace(4*4))
	n, oobn, flags, _, err := d.ctl.ReadMsgUnix(head, oob)
	if err != nil {
		return -1, err
	}
	if n == 0 {
		return -1, io.EOF
	}
	fds, err := rights(oob[:oobn])
	if err == nil && flags&syscall.MSG_CTRUNC != 0 {
		err = errors.New("descriptor list truncated")
	}
	if err == nil {
		_, err = io.ReadFull(d.ctl, head[n:])
	}
	var message []byte
	if err == nil {
		message = make([]byte, binary.BigEndian.Uint16(head[1:]))
		_, err = io.ReadFull(d.ctl, message)
	}
	switch {
	case err != nil:
	case head[0] != statusOK:
		err = refusal(message)
		if len(message) == 0 {
			err = refusal("the parent could not open a channel")
		}
	case len(fds) != 1:
		err = refusal(fmt.Sprintf("expected one socket, got %d", len(fds)))
	default:
		return fds[0], nil
	}
	for _, fd := range fds {
		syscall.Close(fd)
	}
	return -1, err
}

func rights(oob []byte) ([]int, error) {
	msgs, err := syscall.ParseSocketControlMessage(oob)
	if err != nil {
		return nil, err
	}
	var fds []int
	for i := range msgs {
		got, err := syscall.ParseUnixRights(&msgs[i])
		if err != nil {
			return fds, err
		}
		fds = append(fds, got...)
	}
	return fds, nil
}

type tunnelAddr string

func (a tunnelAddr) Network() string { return "ssh-tunnel" }
func (a tunnelAddr) String() string  { return string(a) }

// tunnelConn reports host:port addresses, not the unnamed socket's empty ones, which ClickHouse refuses.
type tunnelConn struct {
	net.Conn
	remote net.Addr
}

var unspecified = &net.TCPAddr{IP: net.IPv4zero}

func (c *tunnelConn) LocalAddr() net.Addr  { return unspecified }
func (c *tunnelConn) RemoteAddr() net.Addr { return c.remote }
