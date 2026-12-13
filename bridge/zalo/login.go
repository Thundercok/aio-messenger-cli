package main

import (
	"context"
	"errors"
	"fmt"
	"time"

	"maunium.net/go/mautrix/bridgev2"
	"maunium.net/go/mautrix/bridgev2/database"
	"maunium.net/go/mautrix/bridgev2/networkid"
)

// zaloQRLogin drives the sidecar QR flow: show a QR, wait for the phone scan, then create the login.
type zaloQRLogin struct {
	connector *ZaloConnector
	user      *bridgev2.User
	lastCode  string
}

var _ bridgev2.LoginProcessDisplayAndWait = (*zaloQRLogin)(nil)

func (l *zaloQRLogin) completeLogin(ctx context.Context, ownID string) (*bridgev2.LoginStep, error) {
	remoteName := ownID
	if u, err := l.connector.client.GetUser(ctx, ownID); err == nil && u.DisplayName != nil && *u.DisplayName != "" {
		remoteName = *u.DisplayName
	}
	ul, err := l.user.NewLogin(ctx, &database.UserLogin{
		ID:         networkid.UserLoginID(ownID),
		RemoteName: remoteName,
		Metadata:   &ZaloLoginMetadata{OwnID: ownID},
	}, &bridgev2.NewLoginParams{LoadUserLogin: l.connector.LoadUserLogin})
	if err != nil {
		return nil, fmt.Errorf("zalo: save login: %w", err)
	}
	go ul.Client.Connect(l.connector.br.BackgroundCtx)
	return &bridgev2.LoginStep{
		Type:         bridgev2.LoginStepTypeComplete,
		StepID:       "fi.zalo.complete",
		TxnID:        fmt.Sprint(time.Now().UnixNano()),
		Instructions: "Logged in to Zalo as " + remoteName + ".",
		CompleteParams: &bridgev2.LoginCompleteParams{
			UserLoginID: ul.ID,
			UserLogin:   ul,
		},
	}, nil
}

func (l *zaloQRLogin) Start(ctx context.Context) (*bridgev2.LoginStep, error) {
	if st, err := l.connector.client.Status(ctx); err == nil && st.State == "logged_in" && st.OwnID != nil {
		return l.completeLogin(ctx, *st.OwnID)
	}
	if err := l.connector.client.StartQRLogin(ctx); err != nil {
		return nil, err
	}
	st, err := l.connector.client.waitFor(ctx, 500*time.Millisecond, func(st *SidecarStatus) (bool, error) {
		if st.State == "logged_in" && st.OwnID != nil {
			return true, nil
		}
		if st.Error != nil && st.State != "qr_pending" {
			return false, errors.New(*st.Error)
		}
		return st.QRCode != nil, nil
	})
	if err != nil {
		return nil, fmt.Errorf("zalo QR start: %w", err)
	}
	if st.State == "logged_in" && st.OwnID != nil {
		return l.completeLogin(ctx, *st.OwnID)
	}
	return l.qrStep(*st.QRCode), nil
}

func (l *zaloQRLogin) qrStep(code string) *bridgev2.LoginStep {
	l.lastCode = code
	return &bridgev2.LoginStep{
		Type:         bridgev2.LoginStepTypeDisplayAndWait,
		StepID:       "fi.zalo.qr",
		TxnID:        fmt.Sprint(time.Now().UnixNano()),
		Instructions: "Open Zalo on your phone, go to the QR scanner, and scan this code.",
		DisplayAndWaitParams: &bridgev2.LoginDisplayAndWaitParams{
			Type: bridgev2.LoginDisplayTypeQR,
			Data: code,
		},
	}
}

func (l *zaloQRLogin) Wait(ctx context.Context) (*bridgev2.LoginStep, error) {
	st, err := l.connector.client.waitFor(ctx, time.Second, func(st *SidecarStatus) (bool, error) {
		if st.State == "logged_in" {
			return true, nil
		}
		if st.Error != nil && st.State != "qr_pending" && st.State != "qr_scanned" {
			return false, errors.New(*st.Error)
		}
		// QR was refreshed by the sidecar: show the new code.
		if st.QRCode != nil && *st.QRCode != l.lastCode {
			return true, nil
		}
		return false, nil
	})
	if err != nil {
		return nil, err
	}
	if st.State != "logged_in" {
		return l.qrStep(*st.QRCode), nil
	}
	if st.OwnID == nil {
		return nil, errors.New("zalo: sidecar reported login without an own ID")
	}
	return l.completeLogin(ctx, *st.OwnID)
}

// Cancel does nothing: the sidecar is single-account, so logging out here could drop an active session.
func (l *zaloQRLogin) Cancel() {}
