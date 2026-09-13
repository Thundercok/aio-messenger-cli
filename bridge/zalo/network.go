package main

import (
	"context"
	"fmt"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/rs/zerolog"

	"maunium.net/go/mautrix/bridgev2"
	"maunium.net/go/mautrix/bridgev2/database"
	"maunium.net/go/mautrix/bridgev2/networkid"
	"maunium.net/go/mautrix/bridgev2/simplevent"
	"maunium.net/go/mautrix/bridgev2/status"
	"maunium.net/go/mautrix/event"
)

// zaloClient is the NetworkAPI for one Zalo login. It relays through the sidecar.
type zaloClient struct {
	connector *ZaloConnector
	login     *bridgev2.UserLogin
	ownID     string
	log       zerolog.Logger

	cancel context.CancelFunc

	// Message IDs we sent through the sidecar. zca-js re-emits our own sends as
	// self messages, which must not be bridged back into Matrix.
	sentMu sync.Mutex
	sent   map[string]time.Time
}

var _ bridgev2.NetworkAPI = (*zaloClient)(nil)

func newZaloClient(z *ZaloConnector, login *bridgev2.UserLogin) *zaloClient {
	ownID := ""
	if md, ok := login.Metadata.(*ZaloLoginMetadata); ok && md != nil {
		ownID = md.OwnID
	}
	return &zaloClient{
		connector: z,
		login:     login,
		ownID:     ownID,
		log:       login.Log.With().Str("component", "zalo").Logger(),
		sent:      make(map[string]time.Time),
	}
}

func (z *zaloClient) rememberSent(ids ...string) {
	z.sentMu.Lock()
	defer z.sentMu.Unlock()
	now := time.Now()
	for _, id := range ids {
		if id != "" && id != "0" {
			z.sent[id] = now
		}
	}
	// Forget entries older than 2 minutes.
	for id, ts := range z.sent {
		if now.Sub(ts) > 2*time.Minute {
			delete(z.sent, id)
		}
	}
}

func (z *zaloClient) isOurSend(ids ...string) bool {
	z.sentMu.Lock()
	defer z.sentMu.Unlock()
	for _, id := range ids {
		if _, ok := z.sent[id]; ok {
			return true
		}
	}
	return false
}

func (z *zaloClient) Connect(ctx context.Context) {
	runCtx, cancel := context.WithCancel(z.connector.br.BackgroundCtx)
	z.cancel = cancel
	if z.IsLoggedIn() {
		z.login.BridgeState.Send(status.BridgeState{StateEvent: status.StateConnected})
	} else {
		z.login.BridgeState.Send(status.BridgeState{StateEvent: status.StateBadCredentials, Message: "Zalo sidecar not logged in"})
	}
	go z.eventLoop(runCtx)
}

// eventLoop keeps the /events stream open and reconnects with a fixed delay.
func (z *zaloClient) eventLoop(ctx context.Context) {
	client := z.connector.client
	for ctx.Err() == nil {
		err := client.StreamEvents(ctx, func(m SidecarMessage) {
			z.handleSidecarMessage(m)
		})
		if ctx.Err() != nil {
			return
		}
		z.log.Warn().Err(err).Msg("Zalo event stream ended, reconnecting")
		select {
		case <-ctx.Done():
			return
		case <-time.After(5 * time.Second):
		}
	}
}

func (z *zaloClient) Disconnect() {
	if z.cancel != nil {
		z.cancel()
	}
}

func (z *zaloClient) IsLoggedIn() bool {
	st, err := z.connector.client.Status(context.Background())
	return err == nil && st.State == "logged_in"
}

func (z *zaloClient) LogoutRemote(ctx context.Context) {
	z.Disconnect()
	if err := z.connector.client.Logout(ctx); err != nil {
		z.log.Warn().Err(err).Msg("Failed to log out of the Zalo sidecar")
	}
}

func (z *zaloClient) IsThisUser(ctx context.Context, userID networkid.UserID) bool {
	return z.ownID != "" && string(userID) == z.ownID
}

func (z *zaloClient) GetCapabilities(ctx context.Context, portal *bridgev2.Portal) *event.RoomFeatures {
	return &event.RoomFeatures{}
}

func (z *zaloClient) GetChatInfo(ctx context.Context, portal *bridgev2.Portal) (*bridgev2.ChatInfo, error) {
	threadID, isGroup, err := parsePortal(portal.ID)
	if err != nil {
		return &bridgev2.ChatInfo{}, nil
	}
	if isGroup {
		roomType := database.RoomTypeDefault
		members := &bridgev2.ChatMemberList{
			IsFull: false,
			MemberMap: bridgev2.ChatMemberMap{
				networkid.UserID(z.ownID): {
					EventSender: bridgev2.EventSender{
						IsFromMe:    true,
						SenderLogin: z.login.ID,
						Sender:      networkid.UserID(z.ownID),
					},
				},
			},
		}
		info := &bridgev2.ChatInfo{Type: &roomType, Members: members}
		if g, err := z.connector.client.GetGroup(ctx, threadID); err == nil {
			if g.Name != nil && *g.Name != "" {
				name := *g.Name
				info.Name = &name
			}
			if g.TotalMember != nil && *g.TotalMember > 0 {
				members.TotalMemberCount = *g.TotalMember
			}
		}
		return info, nil
	}
	roomType := database.RoomTypeDM
	members := &bridgev2.ChatMemberList{
		IsFull: true,
		Members: []bridgev2.ChatMember{
			{
				EventSender: bridgev2.EventSender{
					IsFromMe:    true,
					SenderLogin: z.login.ID,
					Sender:      networkid.UserID(z.ownID),
				},
			},
			{
				EventSender: bridgev2.EventSender{
					Sender: networkid.UserID(threadID),
				},
			},
		},
	}
	return &bridgev2.ChatInfo{
		Type:    &roomType,
		Members: members,
	}, nil
}

func (z *zaloClient) GetUserInfo(ctx context.Context, ghost *bridgev2.Ghost) (*bridgev2.UserInfo, error) {
	u, err := z.connector.client.GetUser(ctx, string(ghost.ID))
	if err != nil {
		return nil, err
	}
	if u.DisplayName == nil || *u.DisplayName == "" {
		return &bridgev2.UserInfo{}, nil
	}
	name := *u.DisplayName
	return &bridgev2.UserInfo{Name: &name}, nil
}

// parsePortal returns the thread ID and whether it is a group, from a portal ID like "user:123" or "group:456".
func parsePortal(id networkid.PortalID) (threadID string, isGroup bool, err error) {
	switch {
	case strings.HasPrefix(string(id), "user:"):
		return strings.TrimPrefix(string(id), "user:"), false, nil
	case strings.HasPrefix(string(id), "group:"):
		return strings.TrimPrefix(string(id), "group:"), true, nil
	}
	return "", false, fmt.Errorf("unknown Zalo portal ID %q", id)
}

func (z *zaloClient) HandleMatrixMessage(ctx context.Context, msg *bridgev2.MatrixMessage) (*bridgev2.MatrixMessageResponse, error) {
	if msg.Content.MsgType != event.MsgText {
		return nil, fmt.Errorf("zalo: only text messages are supported for now (got %s)", msg.Content.MsgType)
	}
	threadID, isGroup, err := parsePortal(msg.Portal.ID)
	if err != nil {
		return nil, err
	}
	zaloMsgID, err := z.connector.client.SendText(ctx, threadID, isGroup, msg.Content.Body)
	if err != nil {
		return nil, err
	}
	z.rememberSent(zaloMsgID)
	return &bridgev2.MatrixMessageResponse{
		DB: &database.Message{
			ID:        networkid.MessageID(zaloMsgID),
			SenderID:  networkid.UserID(z.ownID),
			Timestamp: time.Now(),
		},
	}, nil
}

// handleSidecarMessage turns one sidecar message into a bridgev2 remote event.
func (z *zaloClient) handleSidecarMessage(m SidecarMessage) {
	if m.IsSelf && z.isOurSend(m.MsgID, m.CliMsgID) {
		return
	}
	if m.MsgID == "" {
		return
	}
	portalKey := portalKeyFor(z.login.ID, m.ThreadID, m.IsGroup)
	senderID := m.SenderID
	if m.IsSelf && (senderID == "" || senderID == "0") {
		senderID = z.ownID
	}
	sender := bridgev2.EventSender{
		IsFromMe: m.IsSelf,
		Sender:   networkid.UserID(senderID),
	}
	if m.IsSelf {
		sender.SenderLogin = z.login.ID
	}
	ts := time.Now()
	if ms, err := strconv.ParseInt(m.TS, 10, 64); err == nil && ms > 0 {
		ts = time.UnixMilli(ms)
	}
	body := m.Content
	text := "[unsupported Zalo message type " + m.MsgType + "]"
	if body != nil {
		text = *body
	}

	evt := &simplevent.Message[string]{
		EventMeta: simplevent.EventMeta{
			Type:         bridgev2.RemoteEventMessage,
			PortalKey:    portalKey,
			Sender:       sender,
			CreatePortal: true,
			Timestamp:    ts,
		},
		Data: text,
		ID:   networkid.MessageID(m.MsgID),
		ConvertMessageFunc: func(ctx context.Context, portal *bridgev2.Portal, intent bridgev2.MatrixAPI, data string) (*bridgev2.ConvertedMessage, error) {
			return &bridgev2.ConvertedMessage{
				Parts: []*bridgev2.ConvertedMessagePart{{
					Type:    event.EventMessage,
					Content: &event.MessageEventContent{MsgType: event.MsgText, Body: data},
				}},
			}, nil
		},
	}
	res := z.connector.br.QueueRemoteEvent(z.login, evt)
	if !res.Success {
		z.log.Warn().Str("msg_id", m.MsgID).Msg("Bridge rejected Zalo message")
	}
}
