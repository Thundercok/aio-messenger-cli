# AIO Messenger v2: Matrix-less architecture

Status as of 2026-12-22: **Phases A to C done, D started.** The core, the connector process
and `--direct` mode exist. The owner's real account has signed in with `--direct login`,
`check` reports the session active, and `--direct` connects and lists chats. Loading history,
sending, and everything added since (replies, reactions, edits, mute, read marks…) have only
been tested offline against fake connectors. Matrix mode is still the default when it is set
up; direct mode is chosen when it is not and a session is saved.

## 1. Current architecture (legacy path)

`aio-messenger` (zsh) starts Synapse, `mautrix-meta`, optionally `mautrix-imessage`, the Zalo
sidecar and `mautrix-zalo`, then builds and runs the Rust TUI. The TUI is a Matrix client.

| Stage | Where | What it does |
|---|---|---|
| Auth | `matrix.rs::load_token` | Reads `access_token` from iamb's `~/Library/Application Support/iamb/profiles/messenger/session.json` |
| Auth (work mode) | `work_client.rs::matrix_password_login` | Matrix password login, token kept in memory only |
| Conversation list | `matrix.rs::spawn_load_rooms` | `GET joined_rooms`, then per room, sequentially: `state/m.room.encryption`, `state/m.room.name`, `members` |
| History | `matrix.rs::spawn_load_messages` | `GET rooms/{id}/messages?dir=b&limit=60`, then `members` again |
| Live updates | `matrix.rs::spawn_sync_loop` | `/sync` long-poll; auto-joins every invite |
| Send | `matrix.rs::spawn_send_message` / `spawn_send_file` | `PUT send/m.room.message`, `POST media/v3/upload` |
| Media | `spawn_fetch_media` / `spawn_fetch_thumb` | `media/download`, `media/thumbnail` by `mxc://` |
| Bridge health / login | `bridges.rs` | Provisioning API probes on bridge ports, cookie login through a Matrix bot room |

### Matrix dependency map

| Dependency | Used by |
|---|---|
| Synapse at `127.0.0.1:8008` | launcher start/stop/readiness, `work_client.rs` URL validation and HTTP agent, every `api_*` call |
| Matrix Client-Server API | `matrix.rs` (rooms, messages, members, sync, join, send, upload, media), `bridges.rs` (login room, bot replies), `work_client.rs` (`whoami`, `logout`, password login) |
| Matrix access token | `matrix.rs::load_token`, `SessionContext` (bearer header, wipe on exit) |
| Matrix room ids | `App.rooms`, `current_room`, frecency file keys, unread map, `UiEvent` variants, `--chat` CLI option |
| `mautrix-meta` | launcher, `bridges.rs` health probe and cookie login, `bridge/meta_login.py` |
| iamb session file | `load_token`, `meta_login.py`, README setup |
| Matrix formats | `MsgEvent.msgtype` (`m.text`, `m.image`), `mxc://` media URLs, ghost-user prefixes in `platform.rs` (`@facebook_`, `@zalo_`, `@imessage_`) to tell platforms apart |

### Performance problems in the legacy path (from the code)

- Room list: `3N + 1` sequential HTTP requests for `N` rooms before anything is shown.
- Every live message in the open room triggers a full 60-message history reload plus a `members` request.
- No optimistic send: a sent message appears only after the sync echo and that reload.
- Encrypted Matrix rooms are filtered out entirely (`is_encrypted_room`).
- One OS thread per request; no cancellation and no timeouts beyond the HTTP agent's.

## 2. Reference: Beirun/messenger-cli

Read at commit `1a1ab75` (2026-11-22). It depends on `messenger-client` from
`rgryta/messenger-sync` pinned at `4dc955e`. Nothing from either was copied into AIO.

| Capability | Gateway backend | Browser backend |
|---|---|---|
| Auth | Cookies captured by `login` (Chrome + CDP `Network.getAllCookies`), user signs in manually | Same Chrome profile; E2EE PIN entered by the user once |
| Session check | `GET messenger.com`, classified by URL and page markers (`classify`) | n/a |
| Conversation list | GraphQL snapshot per preloader database (1 and 95) | n/a |
| History | `FETCH_MESSAGES` task, answer arrives on the sync stream | Rendered DOM only, partial for long threads, may mark read |
| Live updates | Not used by the CLI | Not available |
| Send | Task 46, confirmed by reading the thread back; **plaintext to E2EE 1:1 is dropped silently** | Types into the composer, waits 3 s, reloads, checks the text appears |
| Attachments | Mercury upload, then send task | None |
| Reactions, unsend | Gateway only (group chats) | None |
| Reconnect | None: every command opens and closes its own connection | Chrome launched per command |

### Connection lifecycle

Every gateway operation in the CLI calls `sync_socket`, which does:
`GET messenger.com` (page scrape) → `POST /api/graphql` (snapshot) → WebSocket connect →
`open_sync` → wait up to 10 s for the first push → the task → wait for the answer → close.
A send then reads the thread back on the same short-lived socket. That is two HTTP round trips,
a TLS+WebSocket handshake and several waits per command, which is the request-per-operation
pattern AIO must not inherit.

The protocol crate itself documents the opposite model (`gateway.rs` header): one socket, sync
streams that stay open for the whole connection, live pushes on the stream as long as the client
follows each new cursor, pings every 10 s, close after 30 s of silence. Its `daemon.rs` runs that
as a long-lived loop with reconnects. **AIO has not verified this live.** It is the upstream
author's account, and the first thing a Messenger connector must prove.

### Session handling gaps to fix in AIO's own login

The reference writes cookies with `fs::write` then `chmod 600` (briefly world-readable under a
default umask, not atomic) and overwrites any existing session without asking.

## 3. Licensing

`messenger-client` is `AGPL-3.0-only` (ported from mautrix-meta), and pulls in
`whatsapp-client` (AGPL) and `sqlx` with Postgres. messenger-cli is `AGPL-3.0-only` too. AIO has
no license file, so it is all-rights-reserved today.

| Option | What it means | Cost |
|---|---|---|
| A. AIO becomes AGPL-3.0 and links `messenger-client` | One binary, simplest code | The whole of AIO is AGPL for anyone you give it to; heavy dependency tree (Postgres driver, WhatsApp stack) in the TUI build |
| B. AGPL connector process, AIO core keeps its own license | `aio-connector-messenger` is a separate AGPL program in its own directory or repo; AIO talks to it over the JSON-lines protocol in `tui/src/connector.rs` | Two builds; the connector's source must be offered with its binary. Separate programs talking over a pipe are generally treated as separate works, but this is a judgement, not legal advice |
| C. Own LightSpeed client from scratch | No AGPL code | Large, and a true clean room is no longer possible for anyone who has read the AGPL source |

The current Matrix setup is already option B in spirit: the mautrix bridges are AGPL programs
that AIO only talks to over HTTP. **The owner chose B** (2026-12-14). The connector lives in
`connectors/messenger/` with its own `LICENSE` (AGPL-3.0-only), its own Cargo workspace and
build; the AIO core and TUI link none of its code and keep their current (undeclared) license.

The connector pins messenger-sync `a9f52ba` instead of messenger-cli's `4dc955e`: `4dc955e`
needs whatsapp-sync `11e758d`, which no longer exists upstream. The two messenger-sync
revisions differ only in that dependency line (`crates/client/Cargo.toml`).

## 4. Design

```text
TUI (ratatui) ──reads──> aio_core::Store <──ConnectorEvent── ConnectorHost ══JSON lines══ connector process
                │                             │                                              │
                └──user action──> Command ────┘──────────────────────────────────────────────┘
```

- `tui/src/aio_core.rs`: accounts, conversations, messages, capabilities; ordered and
  de-duplicated message lists; one history request per conversation; LRU history cache;
  optimistic sends reconciled by server id (echo-before-confirm handled); unread counting;
  reconnect state kept; bounded latency metrics.
- `tui/src/connector.rs`: versioned wire types, mapping to core types, a decoder that rejects
  bad lines without keeping their content, a line-length cap, and `ConnectorHost` that spawns
  the connector and shuts it down on drop.
- The boundary is event-shaped (commands out, events in) instead of an async request/response
  trait, because on the gateway a history answer arrives as sync-stream pushes.
- Each conversation carries `Capabilities`. For Messenger, E2EE 1:1 chats must not offer gateway
  sends, since those are dropped silently.
- `connectors/messenger/` (AGPL): an I/O-free `Engine` (state machine: conversation directory,
  one history fetch at a time collected from sync pushes, send by task 46 confirmed by its echo,
  timeouts) driven by `run.rs`, which keeps **one** gateway connection with both sync
  databases (1 inbox, 95 encrypted) open, polls it every 25 ms between commands, saves rotated
  cookies, and reconnects with backoff. `login.rs` is the manual Chrome sign-in.
- `tui/src/direct.rs`: `Direct` owns the core `Store` and the connector, turns connector
  output into `AppEvent`s (`ConnectionChanged`, `ConversationsLoaded`, `ConversationUpdated`,
  `MessageReceived`, `MessageSent(SendResult)`, `Error(AppError)`), and is polled once per
  frame without blocking. `App` projects the store into its existing view model, so the
  rendering code is unchanged. Switching chats sends at most one history request and never
  reloads the list.

### E2EE blocker

Meta's web gateway drops plaintext sends to end-to-end encrypted 1:1 chats without an error
and returns no history for them. The connector marks a chat encrypted when it belongs to sync
group 95, is not a group, or its thread row says so, and gives it `send_text = false` and
`full_history = false`. The core refuses sends there before they leave AIO. messenger-cli
works around this with a real Chrome page (its "browser backend"); porting that would add a
browser per command and is not done. **Today direct mode is usable for group chats only.**

### Metrics

| Metric | Measures |
|---|---|
| `startup.first_list` | TUI start to the first conversation list in the store |
| `conversations.load` | list request to list applied |
| `ui.switch` | opening a chat to its messages in the view model (cache hit or history page) |
| `history.load` | history request to page applied |
| `send.ack` | local send to server confirmation |
| `ui.incoming` | live message read from the connector to view model updated |
| `event.apply` | time to apply one connector event |
| counters | duplicates, cache hits, evictions, reconnects |

`/status` in direct mode prints count, p50 and p95 for each. The connector logs page, snapshot
and gateway connect times to its log. Not measured yet: first frame, reconnect duration.
**No real numbers exist yet**: they need a signed-in account. No metric records ids, names or
message text.

## 5. Phases

| Phase | State |
|---|---|
| A. Audit, prove direct connectivity | Done: the owner signed in, `check` is active, the chat list loads |
| B. Core and Messenger connector | Done, tested offline (`scripts/check.sh` runs every suite, incl. end-to-end runs against a fake connector process) |
| C. TUI on the core, `--direct` mode | Done: `./aio-messenger --direct`; verified with strace that it makes no network connection when signed out and never touches port 8008 |
| D. Real validation and measurements | Started: sign-in and chat list seen on the owner's account; history, sending and `/status` numbers not yet |
| E, F. Default runtime, remove Matrix | Not started; Matrix stays |

## 6. Security rules for the connector

- Login in a visible browser window the user drives; no automation of passwords, MFA or checkpoints.
- Session in a `0600` file written atomically (temp file created `0600`, fsync, rename).
  macOS Keychain: investigated, not implemented. The `security` CLI takes the secret as an
  argument (forbidden here); the Keychain API (e.g. the `security-framework` crate) needs a Mac
  to test. Next step when one is available.
- Refuse to overwrite an existing signed-in session without an explicit re-login command.
- Keep every cookie Meta sets or rotates (page, snapshot, gateway, each redirect hop) and save
  them over the same account only; a session that stops taking rotations gets signed out.
- Folders made for the session and the sign-in browser profile are `0700`; an existing folder
  the session is put in keeps its mode.
- No cookies, tokens or message text in arguments, environment, logs or protocol diagnostics.
- Distinct states for expired session, checkpoint/interstitial and network failure.
