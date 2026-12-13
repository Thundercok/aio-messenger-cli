// mautrix-zalo: a Matrix <-> Zalo puppeting bridge built on mautrix-go bridgev2.
package main

import (
	"maunium.net/go/mautrix/bridgev2/matrix/mxmain"
)

var (
	// Filled at build time with -X linker flags.
	Tag       = "unknown"
	Commit    = "unknown"
	BuildTime = "unknown"
)

func main() {
	br := &mxmain.BridgeMain{
		Name:        "mautrix-zalo",
		URL:         "https://github.com/Thundercok/aio-messenger-cli",
		Description: "A Matrix-Zalo puppeting bridge.",
		Version:     "0.1.0",
		Connector:   &ZaloConnector{},
	}
	br.InitVersion(Tag, Commit, BuildTime)
	br.Run()
}
