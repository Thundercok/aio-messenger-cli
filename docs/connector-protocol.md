# AIO connector protocol, version 1

A connector is a separate program that AIO starts and talks to over its stdin and stdout, one
JSON object per line (UTF-8, `\n` terminated, at most 1 MiB per line). The connector writes
diagnostics to stderr only; AIO sends that to a log file, never to the terminal it draws on.

Every line carries `"v": 1`. A reader rejects a line with another version, invalid JSON or an
unknown `event`/`cmd`, reports it by length only and keeps going. **Error texts never quote the
line**, because a line may hold message text.

The implementations are `tui/src/connector.rs` (host side) and
`connectors/messenger/src/wire.rs` (connector side). Both test against the same file,
[`connector-protocol/sample.jsonl`](connector-protocol/sample.jsonl), which the connector's
encoder generated.

## Commands (AIO → connector)

| `cmd` | Fields | Answer |
|---|---|---|
| `load_conversations` | | `conversations` |
| `load_history` | `conversation`, `before_ms` (optional, exclusive), `limit` | `history` |
| `send` | `conversation`, `local` (AIO's id for the pending message), `content`, `reply_to` (optional: the message answered), `mentions` (optional: `[{"id","name"}]`, people tagged; each one's `@` and `name` is in the text, in that order) | `send_confirmed` or `send_failed`, same `local` |
| `load_more_conversations` | | `conversation_updated` for each older conversation found |
| `react` | `conversation`, `message`, `emoji` (empty removes this account's reaction) | `reaction` from this account, or `action_failed` |
| `edit` | `conversation`, `message` (one of this account's), `text` | `received` with `edited`, or `action_failed` |
| `unsend` | `conversation`, `message` (one of this account's) | `received` with `unsupported` kind `unsent`, or `action_failed` |
| `delete_for_me` | `conversation`, `message` (anyone's) | `removed`, or `action_failed` with action `delete_for_me` |
| `mute` | `conversation`, `until_ms` (negative: until turned on; 0: on now; else the end in ms) | `conversation_updated` with that `muted_until_ms`, or `action_failed` with action `mute` and an empty `message` |
| `mark_read` | `conversation`, `up_to_ms` | nothing; ignored where `open_marks_read` is false or the time is not newer than the last one |
| `shutdown` | | the connector emits `status disconnected` and exits 0 |

AIO closes stdin and kills the process 2 s after `shutdown` if it has not exited.

## Events (connector → AIO)

| `event` | Fields |
|---|---|
| `hello` | `platform` (`messenger`), `account`, `display_name` (optional), `commands` (optional: every `cmd` this connector understands; the host does not send others, and says the connector needs rebuilding). Always the first line. |
| `status` | `status` (`connecting`, `connected`, `reconnecting`, `auth_expired`, `disconnected`, `failed`), `attempt`, `detail` (optional, never secret) |
| `conversations` | `conversations`: the full list, replacing what AIO had |
| `conversation_updated` | `conversation`: one entry, merged |
| `history` | `conversation`, `messages` (oldest first; more than `limit` when the oldest shares its time with older ones, so a page never splits such a run), `reached_start` |
| `received` | `message`: live, including the echo of our own send |
| `send_confirmed` | `conversation`, `local`, `id` (server id), `ts_ms` |
| `send_failed` | `conversation`, `local`, `error` |
| `reaction` | `conversation`, `message`, `actor`, `emoji`: replaces that actor's earlier reaction; empty `emoji` removes it |
| `removed` | `conversation`, `message`: gone from this account's view (deleted for you, here or on another device) |
| `read_by` | `conversation`, `reader`, `up_to_ms`: another person has read the chat up to that message time; sent when it moves forward, never for this account |
| `typing` | `conversation`, `sender`, `typing`: another person started or stopped typing. Messenger repeats `true` about every 3 s, so a host drops it after a few seconds without one |
| `action_failed` | `conversation`, `message` (empty for `mute`), `action` (`react`, `edit`, `unsend`, `delete_for_me`, `mute`), `error`: refused, or not confirmed within 15 s |

A conversation is `id`, `title` (optional; a 1:1 chat without one is named after its peer),
`participants` (`id`, optional `name`), `last_activity_ms`, `unread` (optional: when absent AIO
keeps its own count), `is_group`, `e2ee`, `muted_until_ms` (optional: absent or 0 when
notifications are on, negative when muted until turned off, otherwise the time in ms the mute
ends; AIO does not ring for a muted chat) and `capabilities`:

| Capability | Meaning |
|---|---|
| `send_text` | Text sends are delivered. False means AIO refuses the send before it reaches the connector. |
| `send_attachment` | Files can be sent. |
| `react` | Reactions can be sent. |
| `full_history` | `load_history` returns real pages. |
| `open_marks_read` | The connector takes `mark_read`: AIO marks the chat it shows read on the server while the terminal has focus. |

A message is `id`, `conversation`, `sender`, `from_me`, `ts_ms`, `content`, and optionally
`reply_to` (the id it answers) and `edited` (true when `content` is a later version: AIO
replaces the message with the same `id` instead of adding one).

Message `content` is tagged by `type`: `text` (`text`), `image`/`file`/`video`/`audio`
(`name`, `mime`, optional `size`, `remote_ref`, `path`) or `unsupported` (`kind`, such as
`share` or `poll`).

## Rules

- History messages and live messages may overlap; AIO de-duplicates by message id.
- `received` for our own message can arrive before `send_confirmed`; AIO reconciles both.
- `auth_expired` means only a person can fix it (sign in again). The connector then stops
  trying and waits for `shutdown`.
- Nothing on this channel carries cookies, tokens or passwords.
- Additions within version 1 are optional fields and new events or commands. AIO skips an
  event it does not know instead of treating the connector as broken.
- If the connector process exits, AIO marks pending sends failed (`/retry` sends them
  again), starts it again after 1 s, 4 s and 16 s, then waits for `/reconnect`. It does not
  restart after `auth_expired` or `failed`.
