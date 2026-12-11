//go:build !unix

package tunnel

import (
	"context"
	"errors"
	"net"
	"os"
)

const EnvFD = "DATAGREP_TUNNEL_FD"

type Dialer struct{}

func FromEnv() (*Dialer, error) {
	if _, ok := os.LookupEnv(EnvFD); ok {
		return nil, errors.New("SSH tunnels need Linux or macOS")
	}
	return nil, nil
}

func (*Dialer) Dial(context.Context, string) (net.Conn, error) {
	return nil, errors.New("SSH tunnels need Linux or macOS")
}
