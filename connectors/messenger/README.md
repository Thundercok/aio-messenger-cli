# aio-messenger-connector

The Messenger connector for AIO's direct mode (`./aio-messenger --direct`). It is a separate
program: AIO starts it and talks to it over stdin/stdout with the
[AIO connector protocol](../../docs/connector-protocol.md). No Matrix, Synapse, `mautrix-meta`
or Matrix token is involved.

## License

**AGPL-3.0-only** ([LICENSE](LICENSE)), unlike the rest of this repository, which declares no
license. That was the owner's choice (option B in
[ARCHITECTURE-v2](../../docs/ARCHITECTURE-v2.md#3-licensing)): the connector links
`messenger-client` from [rgryta/messenger-sync](https://github.com/rgryta/messenger-sync)
(AGPL-3.0-only), so the connector is AGPL; the AIO core and TUI only talk to it over a pipe and
link none of its code. If you give someone a build of this connector, you must also offer them
its source. This is not legal advice.

Attribution:

- `messenger-client` (rgryta/messenger-sync, AGPL-3.0-only) is a dependency, pinned by git
  revision in `Cargo.toml`.
- `src/login.rs`, the page classification in `src/web.rs`, the peer-id layout in `src/map.rs`
  and the send task payload in `src/engine.rs` are adapted from
  [Beirun/messenger-cli](https://github.com/Beirun/messenger-cli) (AGPL-3.0-only).

The pin is messenger-sync `a9f52ba`, not the `4dc955e` that messenger-cli uses: `4dc955e`
depends on a whatsapp-sync commit that no longer exists upstream, so it cannot be fetched.
`a9f52ba` differs from it only in that dependency line.

## Build

Rust 1.100 (`rust-toolchain.toml`). The protocol crate is fetched with git:

```sh
CARGO_NET_GIT_FETCH_WITH_CLI=true cargo build --release
```

`./aio-messenger --direct` (and `login`, `doctor`, …) runs this build every time, so after
pulling changes the next start picks them up; a build with nothing to do takes a moment.

## Sign in

```sh
./aio-messenger --direct login            # first time
./aio-messenger --direct login --replace  # after Messenger signed the session out
./aio-messenger --direct check            # is the saved session still signed in?
```

`login` opens Google Chrome (or `$AIO_CHROME`) on messenger.com with its own profile under
`$XDG_DATA_HOME/aio/messenger/chrome-profile` (mode `0700`; it stays signed in to Facebook, and
`logout` deletes it with the session). You sign in yourself, including any two-factor
step or security check; nothing is typed or clicked for you. When the browser holds a signed-in
session, the command reads the cookies over Chrome's DevTools protocol, saves them and prints
only the account id and the file path. It gives up after `$AIO_LOGIN_TIMEOUT` seconds (30 to 3600, default 300).

It never asks for a password or for cookies in the terminal, and takes no secret as an argument.

## Session storage

- File: `$AIO_MESSENGER_SESSION`, else `$XDG_CONFIG_HOME/aio/messenger/session.json`, else
  `~/.config/aio/messenger/session.json`. `aio-messenger-connector path` prints it.
- Written atomically: a temporary file created with mode `0600`, fsynced, renamed, and the
  directory fsynced. Folders made for it are `0700`; a folder that already exists keeps its mode.
- `login` refuses to replace an existing session without `--replace`.
- `run` refuses a session file readable by group or others, and says which `chmod` fixes it.
- Cookies Meta sets or rotates (the page, the snapshots, the gateway, every redirect on the
  way, and `check`) are saved back only if the file still belongs to the same account.
- **macOS Keychain: not implemented.** The `security` command line tool would put the secret in
  its arguments, which the security rules forbid, and the Keychain API could not be tested
  here (no macOS). The file is the only storage for now.

## What works, and what does not

Sign-in, the conversation list and group names were confirmed on a real account. Everything
else in this table, history and sending included, was checked only offline (unit tests on
hand-built protocol rows, a fake connector, and the binary without a session).

| Feature | Group chats | 1:1 chats (end-to-end encrypted) |
|---|---|---|
| Conversation list | Yes, from the page snapshot | Listed, marked 🔒 |
| Unnamed groups | Named after up to 3 other members (`Lan, Minh, Tú +2`), or `Group (N members)` while no names are known | |
| History | Yes, in pages (`/older` in the TUI) | **No**: the gateway returns none |
| Live messages | Yes, on one long-lived gateway connection | **No** |
| Send text | Yes, confirmed when the echo arrives (15 s timeout) | **No**: refused before sending |
| Reactions, replies, edits, unsend, delete for me, mute, @mentions | Sent and shown; sending not yet tried | **No** |
| Read receipts, "is typing", seen by | Yes; not yet tried | **No** |
| Received attachments | Open or save by link (`/o`, `/s`); stickers as pictures; not yet tried | **No** |
| Sending attachments, your own typing state | Not implemented | Not implemented |

End-to-end encryption is the main limit. Since Meta moved 1:1 chats to end-to-end encryption,
the web gateway this connector uses silently drops plaintext sends to them and returns no
history for them. The connector does not try to get around that encryption. messenger-cli
handles those chats by driving a real Chrome page; that is not ported here. Until something
is, **direct mode is useful for group chats only**.

The connector keeps one gateway connection open, follows the sync stream, pings it and
reconnects with backoff (1, 2, 4 … 60 s) while still answering AIO. `load_conversations`
answers from what that connection has learned; it does not fetch the snapshot again.

## Protocol fragility

The gateway (LightSpeed over MQTT-over-WebSocket) is Messenger's private web protocol. It
changes without notice, and so do the page markers used to tell a signed-in page from the
sign-in page or a checkpoint. Expect breakage after Messenger updates. Accounts that use it
may be challenged or limited by Meta.

## Troubleshooting

- The connector's stderr goes to `$AIO_CONNECTOR_LOG`, else
  `$XDG_STATE_HOME/aio/messenger-connector.log`, else
  `~/.local/state/aio/messenger-connector.log` (mode `0600`). It holds timings and errors, never
  cookies or message text.
- "needs you to sign in": run `./aio-messenger --direct login --replace`.
- "Messenger wants a security check confirmed": open messenger.com in your usual browser,
  finish the check there, then start AIO again.
- "… is readable by other users": run the `chmod 600` the message gives.
- `./aio-messenger --direct doctor` reports the toolchain, the browser for `login`, the
  session, a sign-in check and the log's last errors, without secrets.
- In the TUI, `/status` shows the connection state, whether the chat list arrived, the log
  file and the measured timings.
