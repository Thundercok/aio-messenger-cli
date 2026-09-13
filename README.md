# AIO Messenger CLI

A terminal-first Messenger client and local Matrix/Meta bridge. The repository keeps the user-facing terminal clients separate from the infrastructure that connects Matrix to Meta services.

## What is here

| Area | Implementation | Responsibility |
|---|---|---|
| Terminal clients | Rust `ratatui` and Python `textual` | Interactive terminal interfaces |
| Local homeserver | Synapse | Local Matrix endpoint at `127.0.0.1:8008` |
| Meta bridge | `mautrix-meta` | Connects the local Matrix environment to Meta messaging |

The TUI clients communicate with the local Synapse instance; bridge setup and launcher scripts live separately under `bridge/`.

## Usage

```bash
./aio-messenger          # start Synapse, mautrix-meta, then the Rust TUI
./aio-messenger --stop   # stop the background services
python3 bridge/meta_login.py   # log the bridge in to Messenger (paste cookies)
```

## Repository layout

```text
aio-messenger-cli/
├── aio-messenger  # launcher for the services and the TUI
├── tui/       # Rust and Python terminal clients
└── bridge/    # Local Synapse + mautrix-meta setup and launchers
```

## Scope

This repository is the integration workspace, not a hosted messaging service. The documented endpoint is loopback-only. Do not expose the local homeserver or bridge to an untrusted network without configuring the relevant authentication, access controls, and deployment security.

## Development status

The README documents the current repository split and intended local topology. It does not claim production readiness, complete feature parity between the two TUI clients, or a public deployment.

## License

See [LICENSE](LICENSE) if present in this checkout.
