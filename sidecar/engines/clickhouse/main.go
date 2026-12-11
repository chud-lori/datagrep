// Command datagrep-sidecar-clickhouse serves ClickHouse to datagrep over the sidecar protocol.
package main

import "github.com/chud-lori/datagrep/sidecar/common/rpc"

func main() { rpc.Main(engine{}) }
