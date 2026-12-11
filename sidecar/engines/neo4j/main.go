// Command datagrep-sidecar-neo4j serves Neo4j to datagrep over the sidecar protocol.
package main

import "github.com/chud-lori/datagrep/sidecar/common/rpc"

func main() { rpc.Main(engine{}) }
