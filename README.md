# AIO Messenger CLI

A terminal-first Messenger client and local Matrix/Meta bridge. The repository keeps the user-facing terminal clients separate from the infrastructure that connects Matrix to Meta services.

## What is here

| Area | Implementation | Responsibility |
|---|---|---|
| Terminal clients | Rust `ratatui` and Python `textual` | Interactive terminal interfaces |
| Local homeserver | Synapse | Local Matrix endpoint at `127.0.0.1:8008` |
| Meta bridge | `mautrix-meta` | Connects the local Matrix environment to Meta messaging |

The TUI clients talk to the local Synapse instance. The launcher is `aio-messenger` at the root; `bridge/` holds the login helper, the Synapse log config and, locally, the runtime state of the services.

## Usage

```bash
./aio-messenger          # start Synapse, mautrix-meta, then the Rust TUI
./aio-messenger --stop   # stop the background services
python3 bridge/meta_login.py   # log the bridge in to Messenger (paste cookies)
```

## Setup on a fresh clone

The repo holds code only. These local pieces are not in git (`.gitignore`), so each machine makes its own; `./aio-messenger` lists any that are missing.

| Piece | Path | How |
|---|---|---|
| Synapse | `bridge/synapse-venv/` | `python3 -m venv bridge/synapse-venv && bridge/synapse-venv/bin/pip install matrix-synapse` |
| Homeserver config | `bridge/synapse/homeserver.yaml` | `generate-config` for server name `localhost`; set `log_config` to `bridge/synapse/localhost.log.config` and add `bridge/meta/registration.yaml` to `app_service_config_files` |
| Meta bridge | `bridge/bin/mautrix-meta` | a release binary from [mautrix/meta](https://github.com/mautrix/meta) |
| Bridge config | `bridge/meta/config.yaml`, `registration.yaml` | `mautrix-meta -e` writes the example config; then `-g` writes the registration |
| Matrix user | `@me:localhost` | `register_new_matrix_user` against `http://127.0.0.1:8008` |
| Session token | `~/Library/Application Support/iamb/profiles/messenger/session.json` | log in once as `@me` with [iamb](https://github.com/ulyssa/iamb) using a profile named `messenger`; both TUIs and `meta_login.py` read its token |

Then run `./aio-messenger` (it builds the Rust TUI on first start) and `python3 bridge/meta_login.py` once to connect Messenger. The Python client needs `pip install textual`; run it with `python3 tui/messenger_tui.py`.

## Repository layout

```text
aio-messenger-cli/
├── aio-messenger  # launcher for the services and the TUI
├── tui/       # Rust and Python terminal clients
└── bridge/    # meta_login.py, Synapse log config; local runtime state (ignored)
```

## Scope

This repository is the integration workspace, not a hosted messaging service. The documented endpoint is loopback-only. Do not expose the local homeserver or bridge to an untrusted network without configuring the relevant authentication, access controls, and deployment security.

## Development status

The README documents the current repository split and intended local topology. It does not claim production readiness, complete feature parity between the two TUI clients, or a public deployment.

## License

No license file yet, so default copyright applies.
