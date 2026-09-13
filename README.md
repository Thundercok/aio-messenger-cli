# AIO Messenger CLI

A keyboard-driven terminal client for messaging. The current focus is **Facebook Messenger**, with a direct mode that does not depend on Matrix.

## Direct Messenger mode

Direct mode connects the TUI to a separate Messenger connector over a local JSON-lines protocol. It does not use Matrix, Synapse, mautrix, or a Matrix access token.

```sh
./aio-messenger --direct login   # sign in through the Chrome window
./aio-messenger --direct         # start the TUI
```

The login flow is manual: sign in on messenger.com, complete any security checks, and let the connector verify the session before saving it. It does not ask for your password or pasted cookies.

### Current support

- Group conversations: list, paged history, live messages, and text sending.
- Unnamed groups: displayed using member names, or a member count when names are unavailable.
- End-to-end encrypted 1:1 chats: listed, but read-only; history and sending are not available through the web gateway.
- Attachments, reactions, and read receipts: not implemented.

**Status:** tested offline; real-account behavior and performance have not yet been validated.

## Architecture

- `tui/`: Rust `ratatui` terminal interface and the AIO core.
- `connectors/messenger/`: standalone Messenger connector (AGPL-3.0-only).
- `docs/connector-protocol.md`: versioned JSON-lines protocol.
- `docs/ARCHITECTURE-v2.md`: design notes and validation plan.
- `bridge/`: legacy Matrix/Synapse bridge setup.

The launcher rebuilds the Rust TUI and connector when Cargo is available. The older Matrix-based path remains available and is still the default:

```sh
./aio-messenger          # legacy Matrix-based setup
./aio-messenger --stop   # stop its background services
```

## Notes

The Messenger connector uses a private web protocol that may change without notice. Direct mode does not bypass Messenger's end-to-end encryption.

The connector is licensed **AGPL-3.0-only**; see [its README](connectors/messenger/README.md) before redistributing it. The rest of this repository has no declared license.
