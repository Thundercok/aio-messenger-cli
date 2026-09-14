#!/bin/sh
# Runs every test suite and lint in the repository. Exits non-zero on the first failure.
# The Go bridge is built with the pure-Go olm (goolm), so libolm need not be installed.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
export CARGO_NET_GIT_FETCH_WITH_CLI=true

step() { printf '\n== %s\n' "$*"; }

step "connector (connectors/messenger, Rust 1.100 via rust-toolchain.toml)"
(cd "$ROOT/connectors/messenger" && cargo fmt --check && cargo test && cargo clippy --all-targets -- -D warnings)

step "TUI (tui)"
(cd "$ROOT/tui" && cargo fmt --check && cargo test && cargo clippy --all-targets -- -D warnings)

if command -v go >/dev/null 2>&1; then
  step "Zalo bridge (bridge/zalo, -tags goolm)"
  (cd "$ROOT/bridge/zalo" && test -z "$(gofmt -l .)" && go vet -tags goolm ./... && go test -tags goolm ./...)
else
  step "Zalo bridge skipped: go not found"
fi

step "launcher syntax"
if command -v zsh >/dev/null 2>&1; then
  zsh -n "$ROOT/aio-messenger"
  # --help works on a fresh machine: no setup, no build.
  HOME=$(mktemp -d) zsh "$ROOT/aio-messenger" --help | grep -q '^usage:'
else
  echo "skipped: zsh not found"
fi

printf '\nall checks passed\n'
