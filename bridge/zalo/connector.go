// Package main is a mautrix-go bridgev2 network connector for Zalo.
// Zalo protocol work is delegated to the Node sidecar in ./sidecar (zca-js 2.1.2).
package main

import (
	"context"
	"errors"
	"os"

	"maunium.net/go/mautrix/bridgev2"
	"maunium.net/go/mautrix/bridgev2/database"
	"maunium.net/go/mautrix/bridgev2/networkid"
)

var errNotLoggedIn = errors.New("zalo: not logged in")

type ZaloConnector struct {
	br     *bridgev2.Bridge
	Config ZaloConfig
	client *SidecarClient
}

var _ bridgev2.NetworkConnector = (*ZaloConnector)(nil)

// ZaloLoginMetadata is stored per UserLogin. The Zalo session itself lives in the sidecar.
type ZaloLoginMetadata struct {
	OwnID string `json:"own_id"`
}

func (z *ZaloConnector) Init(br *bridgev2.Bridge) {
	z.br = br
}

func (z *ZaloConnector) Start(ctx context.Context) error {
	tokenFile := z.Config.SidecarTokenFile
	if tokenFile == "" {
		tokenFile = os.Getenv("ZALO_SIDECAR_TOKEN_FILE")
	}
	if tokenFile == "" {
		tokenFile = "state/sidecar.token"
	}
	z.client = NewSidecarClient(z.Config.SidecarURL, tokenFile)
	if _, err := z.client.Status(ctx); err != nil {
		// Not fatal: the sidecar may start later. Logins will report the error.
		z.br.Log.Warn().Err(err).Msg("Zalo sidecar not reachable at startup")
	}
	return nil
}

func (z *ZaloConnector) GetName() bridgev2.BridgeName {
	return bridgev2.BridgeName{
		DisplayName:          "Zalo",
		NetworkURL:           "https://chat.zalo.me",
		NetworkID:            "zalo",
		BeeperBridgeType:     "github.com/Thundercok/zalo-bridge",
		DefaultPort:          29340,
		DefaultCommandPrefix: "!zalo",
	}
}

func (z *ZaloConnector) GetDBMetaTypes() database.MetaTypes {
	return database.MetaTypes{
		UserLogin: func() any { return &ZaloLoginMetadata{} },
	}
}

func (z *ZaloConnector) GetCapabilities() *bridgev2.NetworkGeneralCapabilities {
	return &bridgev2.NetworkGeneralCapabilities{}
}

func (z *ZaloConnector) LoadUserLogin(ctx context.Context, login *bridgev2.UserLogin) error {
	login.Client = newZaloClient(z, login)
	return nil
}

func (z *ZaloConnector) GetLoginFlows() []bridgev2.LoginFlow {
	return []bridgev2.LoginFlow{{
		Name:        "QR code",
		Description: "Scan a QR code with the Zalo app",
		ID:          "qr",
	}}
}

func (z *ZaloConnector) CreateLogin(ctx context.Context, user *bridgev2.User, flowID string) (bridgev2.LoginProcess, error) {
	if flowID != "qr" {
		return nil, bridgev2.ErrInvalidLoginFlowID
	}
	return &zaloQRLogin{connector: z, user: user}, nil
}

func (z *ZaloConnector) GetBridgeInfoVersion() (info, capabilities int) {
	return 1, 1
}

// portalKeyFor maps a Zalo thread to a bridgev2 portal.
// DMs are per login; groups are shared.
func portalKeyFor(loginID networkid.UserLoginID, threadID string, isGroup bool) networkid.PortalKey {
	if isGroup {
		return networkid.PortalKey{ID: networkid.PortalID("group:" + threadID)}
	}
	return networkid.PortalKey{ID: networkid.PortalID("user:" + threadID), Receiver: loginID}
}
