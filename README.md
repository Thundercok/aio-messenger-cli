# AIO Messenger CLI

**Your messages. One terminal.**

A terminal-first messaging client for bringing conversations from **Zalo, Facebook Messenger, and iMessage** into one keyboard-driven workspace.

AIO Messenger CLI is built around a simple idea: messaging should feel at home in the terminal, without having to keep switching between separate desktop and web applications.

## What it is

AIO Messenger CLI is a personal, multi-platform messaging client—not a hosted messaging service. It brings a terminal interface together with the integrations and local services needed to connect messaging platforms.

The project currently includes:

- **Terminal interfaces:** Rust `ratatui` and Python `textual` clients.
- **Local messaging infrastructure:** a Synapse homeserver at `127.0.0.1:8008`.
- **Messenger integration:** `mautrix-meta`, connecting the local Matrix environment to Meta messaging.

The intended platform scope is Zalo, Facebook Messenger, and iMessage. The implementation documented in this repository currently describes the Matrix/Meta path for Messenger; Zalo and iMessage setup and integration details are not yet documented here.

## Current architecture

| Component | Technology | Role |
|---|---|---|
| Terminal clients | Rust `ratatui`, Python `textual` | Interactive terminal interfaces |
| Local homeserver | Synapse | Local Matrix endpoint at `127.0.0.1:8008` |
| Messenger bridge | `mautrix-meta` | Connects the local Matrix environment to Meta messaging |
| Launcher | `aio-messenger` | Starts the local services and Rust TUI |

The terminal clients communicate with the local Synapse instance. The root-level `aio-messenger` script launches the services; `bridge/` contains the Messenger login helper, Synapse logging configuration, and local runtime state.

## Running the current Messenger setup

```bash
./aio-messenger                    # start Synapse, mautrix-meta, then the Rust TUI
./aio-messenger --stop             # stop the background services
python3 bridge/meta_login.py       # log the bridge in to Messenger (paste cookies)
```

To run the Python terminal client:

```bash
pip install textual
python3 tui/messenger_tui.py
```

## Setting up the local Messenger bridge

The repository contains the code, not the generated local service state. These pieces are created on each machine and are excluded from git.

| Piece | Path | Setup |
|---|---|---|
| Synapse | `bridge/synapse-venv/` | `python3 -m venv bridge/synapse-venv && bridge/synapse-venv/bin/pip install matrix-synapse` |
| Homeserver config | `bridge/synapse/homeserver.yaml` | Generate a config for server name `localhost`; set `log_config` to `bridge/synapse/localhost.log.config` and add `bridge/meta/registration.yaml` to `app_service_config_files`. |
| Meta bridge | `bridge/bin/mautrix-meta` | Obtain a release binary from [mautrix/meta](https://github.com/mautrix/meta). |
| Bridge config | `bridge/meta/config.yaml`, `registration.yaml` | Run `mautrix-meta -e` to write the example config, then `mautrix-meta -g` to generate the registration. |
| Matrix user | `@me:localhost` | Register with `register_new_matrix_user` against `http://127.0.0.1:8008`. |
| Session token | `~/Library/Application Support/iamb/profiles/messenger/session.json` | Log in once as `@me` with [iamb](https://github.com/ulyssa/iamb), using a profile named `messenger`. The terminal clients and `meta_login.py` read this token. |

After setup, run `./aio-messenger` (the Rust TUI is built on first start), then run `python3 bridge/meta_login.py` to connect Messenger.

## Repository layout

```text
aio-messenger-cli/
├── aio-messenger  # launcher for the local services and Rust TUI
├── tui/           # Rust and Python terminal clients
└── bridge/        # Messenger login helper and Synapse configuration
```

## Scope and security

This is a local integration workspace, not a hosted messaging service. The documented homeserver endpoint is loopback-only. Do not expose the homeserver or bridge to an untrusted network without configuring appropriate authentication, access controls, and deployment security.

## Direct mode (Matrix-less, experimental)

`./aio-messenger --direct` runs the TUI against Messenger with no Matrix, Synapse, bridge,
token or port 8008. The TUI talks to an AIO-owned core (`tui/src/aio_core.rs`), which talks to a
separate connector process ([`connectors/messenger`](connectors/messenger/README.md)) over the
[connector protocol](docs/connector-protocol.md).

```sh
./aio-messenger --direct login   # sign in yourself in the Chrome window it opens
./aio-messenger --direct         # the TUI; /status shows timings, /older loads history
```

- The connector is **AGPL-3.0-only** and is a separate program; read its README before you
  distribute it.
- **Not yet verified against a real account.** Everything is tested offline only.
- **Group chats only.** End-to-end encrypted 1:1 chats are listed but read-only and empty:
  Messenger's web gateway returns no history for them and drops sends to them.
- No media, reactions or read receipts in direct mode yet.
- The Matrix path below is unchanged and is still the default.

Design, measurements to take and phases: [docs/ARCHITECTURE-v2.md](docs/ARCHITECTURE-v2.md).

## Development status

This repository is evolving. The current documented and runnable integration path is the local Matrix/Synapse + `mautrix-meta` Messenger setup. This README does not claim complete feature parity between the Rust and Python clients, production readiness, or completed Zalo and iMessage integrations.

## License

No license file is present yet. Until one is added, the repository remains under default copyright.
