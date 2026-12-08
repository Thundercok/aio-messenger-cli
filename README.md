# aio-messenger-cli

All-in-one terminal Messenger client and local Matrix/Meta bridge.

## Structure
- `tui/` — Rust (`ratatui`) and Python (`textual`) terminal UI clients talking to local Synapse (`http://127.0.0.1:8008`).
- `bridge/` — Local Synapse + `mautrix-meta` bridge setup and launcher scripts.
