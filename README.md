# AIO Messenger CLI

A keyboard-driven terminal client for messaging. The current focus is **Facebook Messenger**, with a direct mode that does not depend on Matrix.

## Direct Messenger mode

Direct mode connects the TUI to a separate Messenger connector over a local JSON-lines protocol. It does not use Matrix, Synapse, mautrix, or a Matrix access token.

```sh
./aio-messenger --direct login   # sign in through the Chrome window
./aio-messenger --direct         # start the TUI
./aio-messenger --direct doctor  # toolchain, session, sign-in check, log summary
./aio-messenger --direct logout  # delete the saved session
```

`AIO_MODE=direct` makes direct mode the default. Without Matrix set up and with a saved
Messenger session, `./aio-messenger` picks direct mode by itself (`--matrix` forces Matrix).
The connector needs Rust 1.100 or newer (rustup reads `connectors/messenger/rust-toolchain.toml`).

Commands in direct mode: `/older` (or scroll up at the top) for earlier messages, `/more`
for older chats, `/retry` to send the last failed message again, `/reconnect` after the
connector stopped, `/o` and `/s` to open or save the newest attachment (`/o 2` for the one before)
(`~/Downloads/messenger`), `/status` for timings. `AIO_BELL=0` turns off the terminal bell
for new messages; `AIO_NOTIFY=1` also shows a desktop notification naming the chat (not the
message) in terminals that take OSC 9, such as iTerm2, kitty, WezTerm and Ghostty. The chat on screen is marked read on Messenger while the terminal has focus, as the app does
(`AIO_READ_RECEIPTS=0` turns that off; not yet tried on a real account). Chats you muted in Messenger show 🔕 and do not ring (read from Messenger's
thread list; not yet tried on a real account).

- `/reply TEXT` answers the newest message from someone else.
- `/react 👍` reacts to that message; `/react 👍 3` to the third newest; `/unreact [N]` removes yours.
- `/edit TEXT` changes your newest sent message; `/unsend` (typed twice within 10 s) removes it for everyone.
- `/link [N]` opens the newest (or N-th newest) link in the chat; `/copy [N]` copies a message's text through the terminal (OSC 52).
- `/mute` silences the chat until you `/unmute` it; `/mute 15m`, `/mute 8h` or `/mute 1d` for a while. It changes the setting on Messenger too (not yet tried on a real account).
- `/find TEXT` looks through the loaded messages of the chat, ignoring case and Vietnamese marks, and shows how far back each match is, for `/copy N` or `/react 👍 N`.
- A pasted block keeps its line breaks; Alt+Enter adds one.

The login flow is manual: sign in on messenger.com, complete any security checks, and let the connector verify the session before saving it. It does not ask for your password or pasted cookies.

### Current support

- Group conversations: list, paged history, live messages, and text sending.
- Unnamed groups: displayed using member names, or a member count when names are unavailable.
- Edits, replies and reactions: shown, and can be sent (`/reply`, `/react`, `/edit`, `/unsend`; sending these has not been tried on a real account yet). Received attachments: open or save by link.
- End-to-end encrypted 1:1 chats: listed, but read-only; history and sending are not available through the web gateway.
- Stickers arrive as pictures (`/o` opens one); a shared post or link shows its title and link when Messenger sends them. Not yet seen on a real account.
- Read receipts are sent for the chat on screen (`AIO_READ_RECEIPTS=0` turns them off); muted chats do not ring. Not yet tried on a real account.
- Sending attachments, typing indicators, seen-by: not implemented.

**Status:** tested offline; real-account behavior and performance have not yet been validated.
Sign-in, listing and group names were confirmed on a real account; history, sending, edits,
reactions, attachments and reconnects have only been tested against recorded or synthetic data.

## Architecture

- `tui/`: Rust `ratatui` terminal interface and the AIO core.
- `connectors/messenger/`: standalone Messenger connector (AGPL-3.0-only).
- `docs/connector-protocol.md`: versioned JSON-lines protocol.
- `docs/ARCHITECTURE-v2.md`: design notes and validation plan.
- `bridge/`: legacy Matrix/Synapse bridge setup.

`scripts/check.sh` runs every test suite and lint (the Zalo bridge with `-tags goolm`, so
libolm is not needed).

The launcher rebuilds the Rust TUI and connector when Cargo is available. The older Matrix-based path remains available and is still the default:

```sh
./aio-messenger          # legacy Matrix-based setup
./aio-messenger --stop   # stop its background services
```

## Notes

The Messenger connector uses a private web protocol that may change without notice. Direct mode does not bypass Messenger's end-to-end encryption.

The connector is licensed **AGPL-3.0-only**; see [its README](connectors/messenger/README.md) before redistributing it. The rest of this repository has no declared license.
