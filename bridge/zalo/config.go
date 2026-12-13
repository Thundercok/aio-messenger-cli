package main

import (
	_ "embed"

	"go.mau.fi/util/configupgrade"
)

//go:embed example-config.yaml
var exampleNetworkConfig string

type ZaloConfig struct {
	// SidecarURL is where the Node zca-js sidecar listens. Keep it on loopback.
	SidecarURL string `yaml:"sidecar_url"`
	// SidecarTokenFile holds the 0600 bearer token created by the Node sidecar.
	SidecarTokenFile string `yaml:"sidecar_token_file"`
}

func (z *ZaloConnector) GetConfig() (string, any, configupgrade.Upgrader) {
	return exampleNetworkConfig, &z.Config, configupgrade.SimpleUpgrader(func(helper configupgrade.Helper) {
		helper.Copy(configupgrade.Str, "sidecar_url")
		helper.Copy(configupgrade.Str, "sidecar_token_file")
	})
}
