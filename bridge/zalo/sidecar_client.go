package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"strings"
	"time"
)

// SidecarClient talks to the local Node sidecar (zca-js wrapper) over HTTP.
type SidecarClient struct {
	BaseURL   string
	Token     string
	TokenFile string
	HTTP      *http.Client
}

func NewSidecarClient(baseURL, tokenFile string) *SidecarClient {
	return &SidecarClient{
		BaseURL:   strings.TrimRight(baseURL, "/"),
		Token:     strings.TrimSpace(os.Getenv("ZALO_SIDECAR_TOKEN")),
		TokenFile: tokenFile,
		// No overall timeout: /events is a long-lived stream.
		HTTP: &http.Client{},
	}
}

func (c *SidecarClient) bearerToken() (string, error) {
	if c.Token != "" {
		return c.Token, nil
	}
	if c.TokenFile == "" {
		return "", fmt.Errorf("sidecar auth token not configured")
	}
	b, err := os.ReadFile(c.TokenFile)
	if err != nil {
		return "", fmt.Errorf("read sidecar token %s: %w", c.TokenFile, err)
	}
	tok := strings.TrimSpace(string(b))
	if tok == "" {
		return "", fmt.Errorf("sidecar token %s is empty", c.TokenFile)
	}
	return tok, nil
}

type SidecarStatus struct {
	State   string  `json:"state"`
	QRImage *string `json:"qr_image"`
	QRCode  *string `json:"qr_code"`
	OwnID   *string `json:"own_id"`
	Error   *string `json:"error"`
}

type SidecarMessage struct {
	ThreadID    string  `json:"thread_id"`
	IsGroup     bool    `json:"is_group"`
	IsSelf      bool    `json:"is_self"`
	SenderID    string  `json:"sender_id"`
	MsgID       string  `json:"msg_id"`
	CliMsgID    string  `json:"cli_msg_id"`
	TS          string  `json:"ts"`
	DisplayName string  `json:"display_name"`
	MsgType     string  `json:"msg_type"`
	Content     *string `json:"content"`
}

type SidecarUser struct {
	ID          string  `json:"id"`
	DisplayName *string `json:"display_name"`
}

type SidecarGroup struct {
	ID          string  `json:"id"`
	Name        *string `json:"name"`
	TotalMember *int    `json:"total_member"`
}

func (c *SidecarClient) do(ctx context.Context, method, path string, body any, out any) error {
	var rd io.Reader
	if body != nil {
		b, err := json.Marshal(body)
		if err != nil {
			return err
		}
		rd = bytes.NewReader(b)
	}
	req, err := http.NewRequestWithContext(ctx, method, c.BaseURL+path, rd)
	if err != nil {
		return err
	}
	tok, err := c.bearerToken()
	if err != nil {
		return fmt.Errorf("sidecar %s %s: %w", method, path, err)
	}
	req.Header.Set("Authorization", "Bearer "+tok)
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	resp, err := c.HTTP.Do(req)
	if err != nil {
		return fmt.Errorf("sidecar %s %s: %w", method, path, err)
	}
	defer resp.Body.Close()
	if resp.StatusCode >= 300 {
		msg, _ := io.ReadAll(io.LimitReader(resp.Body, 512))
		return fmt.Errorf("sidecar %s %s: HTTP %d: %s", method, path, resp.StatusCode, strings.TrimSpace(string(msg)))
	}
	if out == nil {
		return nil
	}
	return json.NewDecoder(resp.Body).Decode(out)
}

func (c *SidecarClient) Status(ctx context.Context) (*SidecarStatus, error) {
	var st SidecarStatus
	if err := c.do(ctx, http.MethodGet, "/status", nil, &st); err != nil {
		return nil, err
	}
	return &st, nil
}

func (c *SidecarClient) StartQRLogin(ctx context.Context) error {
	return c.do(ctx, http.MethodPost, "/login/qr", struct{}{}, nil)
}

func (c *SidecarClient) Logout(ctx context.Context) error {
	return c.do(ctx, http.MethodPost, "/logout", struct{}{}, nil)
}

func (c *SidecarClient) SendText(ctx context.Context, threadID string, isGroup bool, text string) (string, error) {
	var out struct {
		MsgID *string `json:"msg_id"`
	}
	body := map[string]any{"threadId": threadID, "is_group": isGroup, "text": text}
	if err := c.do(ctx, http.MethodPost, "/send", body, &out); err != nil {
		return "", err
	}
	if out.MsgID == nil {
		return "", nil
	}
	return *out.MsgID, nil
}

func (c *SidecarClient) GetUser(ctx context.Context, userID string) (*SidecarUser, error) {
	var u SidecarUser
	if err := c.do(ctx, http.MethodGet, "/user/"+url.PathEscape(userID), nil, &u); err != nil {
		return nil, err
	}
	return &u, nil
}

func (c *SidecarClient) GetGroup(ctx context.Context, groupID string) (*SidecarGroup, error) {
	var g SidecarGroup
	if err := c.do(ctx, http.MethodGet, "/group/"+url.PathEscape(groupID), nil, &g); err != nil {
		return nil, err
	}
	return &g, nil
}

// StreamEvents subscribes to /events and calls onMessage for each message event.
// It returns when ctx is cancelled or the stream breaks; callers decide whether to reconnect.
func (c *SidecarClient) StreamEvents(ctx context.Context, onMessage func(SidecarMessage)) error {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, c.BaseURL+"/events", nil)
	if err != nil {
		return err
	}
	tok, err := c.bearerToken()
	if err != nil {
		return fmt.Errorf("sidecar events: %w", err)
	}
	req.Header.Set("Authorization", "Bearer "+tok)
	req.Header.Set("Accept", "text/event-stream")
	resp, err := c.HTTP.Do(req)
	if err != nil {
		return fmt.Errorf("sidecar events: %w", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return fmt.Errorf("sidecar events: HTTP %d", resp.StatusCode)
	}

	scanner := bufio.NewScanner(resp.Body)
	scanner.Buffer(make([]byte, 0, 64*1024), 4*1024*1024)
	var event string
	for scanner.Scan() {
		line := scanner.Text()
		switch {
		case strings.HasPrefix(line, "event: "):
			event = strings.TrimPrefix(line, "event: ")
		case strings.HasPrefix(line, "data: "):
			if event != "message" {
				continue
			}
			var m SidecarMessage
			if err := json.Unmarshal([]byte(strings.TrimPrefix(line, "data: ")), &m); err != nil {
				continue
			}
			onMessage(m)
		case line == "":
			event = ""
		}
	}
	if err := scanner.Err(); err != nil && ctx.Err() == nil {
		return err
	}
	return nil
}

// waitFor polls /status until done returns true or ctx ends.
func (c *SidecarClient) waitFor(ctx context.Context, interval time.Duration, done func(*SidecarStatus) (bool, error)) (*SidecarStatus, error) {
	t := time.NewTicker(interval)
	defer t.Stop()
	for {
		st, err := c.Status(ctx)
		if err != nil {
			return nil, err
		}
		ok, err := done(st)
		if err != nil {
			return st, err
		}
		if ok {
			return st, nil
		}
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-t.C:
		}
	}
}
