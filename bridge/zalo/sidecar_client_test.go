package main

import (
	"context"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

type roundTripFunc func(*http.Request) (*http.Response, error)

func (f roundTripFunc) RoundTrip(r *http.Request) (*http.Response, error) {
	return f(r)
}

func TestSidecarClientSendsBearerTokenFromFile(t *testing.T) {
	t.Setenv("ZALO_SIDECAR_TOKEN", "")
	dir := t.TempDir()
	tokPath := filepath.Join(dir, "sidecar.token")
	if err := os.WriteFile(tokPath, []byte("secret-test-token\n"), 0o600); err != nil {
		t.Fatal(err)
	}

	var gotAuth string
	c := NewSidecarClient("http://127.0.0.1:29341", tokPath)
	c.HTTP = &http.Client{
		Transport: roundTripFunc(func(r *http.Request) (*http.Response, error) {
			gotAuth = r.Header.Get("Authorization")
			if gotAuth != "Bearer secret-test-token" {
				return &http.Response{
					StatusCode: http.StatusUnauthorized,
					Body:       io.NopCloser(strings.NewReader(`{"error":"unauthorized"}`)),
					Header:     make(http.Header),
				}, nil
			}
			if r.URL.Path == "/events" {
				return &http.Response{
					StatusCode: http.StatusOK,
					Body:       io.NopCloser(strings.NewReader("event: message\ndata: {\"thread_id\":\"42\",\"msg_id\":\"m1\"}\n\n")),
					Header:     http.Header{"Content-Type": []string{"text/event-stream"}},
				}, nil
			}
			return &http.Response{
				StatusCode: http.StatusOK,
				Body:       io.NopCloser(strings.NewReader(`{"state":"logged_in"}`)),
				Header:     http.Header{"Content-Type": []string{"application/json"}},
			}, nil
		}),
	}

	st, err := c.Status(context.Background())
	if err != nil {
		t.Fatalf("Status failed: %v", err)
	}
	if st.State != "logged_in" {
		t.Fatalf("unexpected state %q", st.State)
	}
	if gotAuth != "Bearer secret-test-token" {
		t.Fatalf("expected bearer header, got %q", gotAuth)
	}

	gotAuth = ""
	var gotMsg SidecarMessage
	if err := c.StreamEvents(context.Background(), func(m SidecarMessage) { gotMsg = m }); err != nil {
		t.Fatalf("StreamEvents failed: %v", err)
	}
	if gotAuth != "Bearer secret-test-token" {
		t.Fatalf("expected bearer header on /events, got %q", gotAuth)
	}
	if gotMsg.ThreadID != "42" {
		t.Fatalf("unexpected message %+v", gotMsg)
	}
}

func TestSidecarClientMissingTokenFails(t *testing.T) {
	t.Setenv("ZALO_SIDECAR_TOKEN", "")
	c := NewSidecarClient("http://127.0.0.1:29341", filepath.Join(t.TempDir(), "missing.token"))
	if _, err := c.Status(context.Background()); err == nil {
		t.Fatal("expected error when token file is missing")
	}
}
