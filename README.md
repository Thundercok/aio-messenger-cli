# AIO Messenger CLI

A keyboard-driven terminal client for messaging. The current focus is **Facebook Messenger**, with a direct mode that does not depend on Matrix.

## Install

You need:

- **Rust through [rustup](https://rustup.rs)**. The connector pins Rust 1.100
  (`connectors/messenger/rust-toolchain.toml`) and rustup fetches it by itself; a plain `rustc`
  older than 1.100 is refused with a message.
- **git** (Cargo fetches one dependency by git revision).
- **A C compiler**, which Rust links with and two dependencies build with: on macOS
  `xcode-select --install` (it brings git too); on Debian or Ubuntu `sudo apt install build-essential`.
- **Google Chrome or Chromium** for signing in. Another Chromium-based browser works through
  `AIO_CHROME=/path/to/browser`.
- **zsh** to run the `./aio-messenger` launcher (macOS has it; on Linux install `zsh`).

```sh
git clone https://github.com/Thundercok/aio-messenger-cli
cd aio-messenger-cli
./aio-messenger --direct login   # first run builds both programs: several minutes
```

To run it from any folder, link it onto your PATH, for example
`ln -s "$PWD/aio-messenger" ~/.local/bin/aio` (then `aio --direct`); it still finds its own folder.

## First run

```sh
./aio-messenger --direct login   # opens Chrome: sign in to messenger.com, pass any checks
./aio-messenger --direct         # start the TUI (`--direct Lan` opens the first chat named like Lan)
./aio-messenger --direct doctor  # toolchain, browser, session, sign-in check, log summary
./aio-messenger --direct logout  # delete the saved session and the sign-in browser profile
./aio-messenger --help           # every command and setting, without building anything
```

Sign-in is manual: you sign in on messenger.com in the window that opens, and the connector
saves the session only after Messenger accepts it. It never asks for your password or pasted
cookies. When Messenger later signs the session out, run `./aio-messenger --direct login --replace`.

Over plain SSH there is no screen for the Chrome window, so `login` stops and says so. Sign in
on a computer with a screen, then copy the saved session file (shown by `doctor`, mode 600; it is
a secret) to the same path on the server, for example with `scp`. `ssh -X` with an X server on
your side also works.

Direct mode talks to a separate Messenger connector over a local JSON-lines protocol; it does
not use Matrix, Synapse, mautrix or a Matrix access token. With no Matrix setup and a saved
session, plain `./aio-messenger` picks direct mode by itself; `AIO_MODE=direct` makes it the
default everywhere. `login`, `doctor`, `logout`, `check` and `path` work without `--direct` too.

## Commands

Type a message and press Enter to send it. Commands start with `/`; `/help` lists them.

- `/reply TEXT` answers the newest message from someone else.
- `/react 👍` reacts to that message; `/react 👍 3` to the third newest; `/unreact [N]` removes yours.
  Messenger's own reactions also go by name: `/react like`, `love`, `haha`, `wow`, `sad`, `angry`.
- `/edit TEXT` changes your newest sent message; `/unsend` (typed twice within 10 s) removes it for everyone.
- In a group, `@name` tags a member (a whole name, or one word that only one member's name has, like `@lan`); Tab after `@` and a few letters completes the name. Not yet tried on a real account.
- `/delete [N]` (typed twice within 10 s) removes the newest (or N-th newest) message from your view only; the others keep it. Not yet tried on a real account.
- `/o` and `/s` open or save the newest attachment of any kind (`/o 2` for the one before) to `~/Downloads/messenger`; each attachment shows its number. `/o` plays a voice message in your default player. Files that would run a program when opened (`.command`, `.terminal`, apps, installers, scripts) are saved but not opened. On macOS, saved files carry the "downloaded from the internet" mark, so Finder asks before one runs. On macOS, pictures also show a small preview (made with `sips`).
- `/link [N]` opens the newest (or N-th newest) link in the chat; `/copy [N]` copies a message's text: with pbcopy on macOS, wl-copy or xclip on a Linux desktop, and through the terminal (OSC 52) over SSH.
- `/find TEXT` looks through the loaded messages of the chat, ignoring case, and shows how far back each match is, for `/copy N` or `/react 👍 N`.
- Searching (`/find`, the chat picker, `--direct NAME`, Tab after `@`) ignores Vietnamese marks you leave out: `lan` finds Lan and Lân, `lân` finds only Lân.
- `/mute` silences the chat until you `/unmute` it; `/mute 15m`, `/mute 8h` or `/mute 1d` for a while. It changes the setting on Messenger too (not yet tried on a real account).
- `/pin` keeps the chat at the top of the list (📌), `/unpin` undoes it; pins are saved by chat id only.
- `/older` (or scroll up at the top) loads earlier messages; `/more` loads older chats.
- `/retry` sends the last failed message again; `/reconnect` restarts a stopped connector; `/status` shows the connection, the log file and timings.
- A pasted block keeps its line breaks; ^J adds one. Alt+Enter does too where the terminal sends Alt
  (on macOS: Terminal "Use Option as Meta key", iTerm2 Option key "Esc+"); without that it is a plain Enter.
- Quitting right after sending waits up to 3 s for Messenger to confirm, then names any message
  that was not confirmed or was marked "not sent" (unsent text is not kept after quitting).
- A mistyped command (`/unsnd`) is not sent to the chat; start a message with `//` to send text that
  begins with `/`.
- Sending is paced: a 6th message within 5 seconds, or a 31st within a minute, fails with "sending too
  fast" instead of reaching Messenger; `/retry` it a moment later.

## Keys

- Docked (the default, under your shell prompt): with the input empty, ←→ previous or next
  chat, ↑↓ the chat picker and ^U the next unread chat; ^O pick a chat by name, PgUp/PgDn
  scroll, End back to the newest, ^F full screen, ^D or ^C quit.
- Full screen: ↑↓ or j/k chats, `/` search, ^B hide the chat list, Enter or Tab (or any other letter) to the input,
  Esc back to the list, ^U/^D or PgUp/PgDn scroll, ^F dock again, ^C (or q in the list) quit.
- To start full screen, run `./aio-messenger --direct -s`; `-l 16` starts with a taller dock
  (6 to 24 lines). Inside the app, `/lines 16`, `/tall` and `/short` change the dock height until
  you quit.
- ^Z (both views) suspends the app back to your shell like any other program; `fg` returns.
- With text typed, ^C clears it instead of quitting, and ^D does not quit. Text you have not sent
  stays with its chat when you switch, until you quit.

## Settings

| Variable | Effect |
|---|---|
| `AIO_MODE=direct` | Direct mode without `--direct` |
| `AIO_BELL=0` | No terminal bell for new messages |
| `AIO_NOTIFY=1` | Desktop notification naming the chat (not the message) in terminals that take OSC 9: iTerm2, kitty, WezTerm, Ghostty |
| `AIO_READ_RECEIPTS=0` | Do not mark the chat on screen as read on Messenger |
| `AIO_CHROME=/path` | Browser used for sign-in |
| `AIO_LOGIN_TIMEOUT=600` | Seconds `login` waits for you to finish signing in (30 to 3600, default 300) |
| `AIO_PINS=/path` | Where pinned chats are saved (default `~/.config/aio/pins.json`) |
| `AIO_MESSENGER_SESSION=/path` | Where the session is saved (default `~/.config/aio/messenger/session.json`) |
| `AIO_MESSENGER_CONNECTOR=/path` | Connector program the TUI starts (the launcher sets it to the one it built) |
| `AIO_CONNECTOR_LOG=/path` | Where the connector writes its log (default `~/.local/state/aio/messenger-connector.log`) |

On/off settings (`AIO_BELL`, `AIO_NOTIFY`, `AIO_READ_RECEIPTS`) take `1`/`0`, `true`/`false`,
`yes`/`no` or `on`/`off`.

The chat on screen is marked read on Messenger while the terminal has focus, as the app does.
Chats you muted in Messenger show 🔕 and do not ring.

## What works

- Group conversations: list, paged history, live messages, and text sending.
- Unnamed groups: displayed using member names, or a member count when names are unavailable.
- Edits, replies and reactions: shown, and can be sent (`/reply`, `/react`, `/edit`, `/unsend`; sending these has not been tried on a real account yet). Received attachments: open or save by link.
- End-to-end encrypted 1:1 chats: listed, but read-only; history and sending are not available through the web gateway.
- Stickers arrive as pictures (`/o` opens one); a shared post or link shows its title and link when Messenger sends them. Not yet seen on a real account.
- Read receipts are sent for the chat on screen (`AIO_READ_RECEIPTS=0` turns them off); muted chats do not ring. Not yet tried on a real account.
- "Lan is typing…" under the messages, and "✓ Seen by …" under your newest sent message. Not yet tried on a real account.
- Sending attachments, sending your own typing state: not implemented.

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

The launcher rebuilds the Rust TUI and connector when Cargo is available.

## Matrix mode (older setup)

The Matrix-based path (Synapse plus mautrix bridges, set up under `bridge/`) still works and
is used when its pieces are present or with `--matrix`:

```sh
./aio-messenger --matrix  # legacy Matrix-based setup
./aio-messenger --stop    # stop its background services
```

## Notes

The Messenger connector uses a private web protocol that may change without notice. Direct mode does not bypass Messenger's end-to-end encryption.

The connector is licensed **AGPL-3.0-only**; see [its README](connectors/messenger/README.md) before redistributing it. The rest of this repository has no declared license.
