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
  HOME=$(mktemp -d) zsh "$ROOT/aio-messenger" --help | grep -q -- "--direct -s \[CHAT\]"
  # Linked onto PATH, it finds its folder and its hints name the link.
  linkdir=$(mktemp -d); ln -s "$ROOT/aio-messenger" "$linkdir/aio"
  (cd / && HOME=$(mktemp -d) PATH="$linkdir:$PATH" aio --help | grep -q '^usage: aio ')
  (cd / && HOME=$(mktemp -d) PATH="$linkdir:$PATH" aio --version | grep -q '^aio-messenger ')
  HOME=$(mktemp -d) zsh "$ROOT/aio-messenger" --version | grep -q '^aio-messenger '
  # doctor reaches its verdict with no session and an empty log (builds the release connector).
  tmp=$(mktemp -d)
  : >"$tmp/connector.log"
  AIO_MESSENGER_SESSION="$tmp/session.json" AIO_CONNECTOR_LOG="$tmp/connector.log" \
    zsh "$ROOT/aio-messenger" --direct doctor 2>/dev/null | grep -q '^result:    not signed in yet'
  # doctor names the browser login would open.
  mkdir "$tmp/bin" && printf '#!/bin/sh\n' >"$tmp/bin/chromium" && chmod +x "$tmp/bin/chromium"
  PATH="$tmp/bin:$PATH" AIO_MESSENGER_SESSION="$tmp/session.json" AIO_CONNECTOR_LOG="$tmp/connector.log" \
    zsh "$ROOT/aio-messenger" --direct doctor 2>/dev/null | grep -q "^browser:   $tmp/bin/chromium (for login)"
  # A build that fails still ends in a verdict: doctor is what a failed build needs.
  printf '#!/bin/sh\necho "error: fake build failure" >&2\nexit 101\n' >"$tmp/bin/cargo" && chmod +x "$tmp/bin/cargo"
  out=$(PATH="$tmp/bin:$PATH" AIO_MESSENGER_SESSION="$tmp/session.json" AIO_CONNECTOR_LOG="$tmp/connector.log" \
    zsh "$ROOT/aio-messenger" --direct doctor 2>&1) || { echo "doctor failed after a failed build: $out"; exit 1; }
  printf '%s\n' "$out" | grep -q 'fake build failure'
  printf '%s\n' "$out" | grep -q '^result:    the connector did not build from this checkout'
  rm "$tmp/bin/cargo"
  # Once built, starting prints nothing of cargo's (it would sit above the docked TUI).
  out=$(AIO_MESSENGER_SESSION="$tmp/session.json" zsh "$ROOT/aio-messenger" --direct path 2>&1)
  [ "$out" = "$tmp/session.json" ] || { echo "launcher printed: $out"; exit 1; }
  # login, doctor, path... mean direct mode without --direct, with or without a session.
  out=$(AIO_MESSENGER_SESSION="$tmp/session.json" zsh "$ROOT/aio-messenger" path 2>&1)
  [ "$out" = "$tmp/session.json" ] || { echo "launcher path without --direct printed: $out"; exit 1; }
  echo '[]' >"$tmp/session.json"
  out=$(AIO_MESSENGER_SESSION="$tmp/session.json" AIO_MODE=matrix zsh "$ROOT/aio-messenger" path 2>&1)
  [ "$out" = "$tmp/session.json" ] || { echo "launcher path with a session printed: $out"; exit 1; }
  rm -rf "$tmp"
  # --stop stops only what this checkout started: a bridge from another folder keeps running.
  if command -v bash >/dev/null 2>&1; then
    tmp=$(mktemp -d)
    mkdir "$tmp/co" && cp "$ROOT/aio-messenger" "$tmp/co/"
    ours="$tmp/co/bridge/bin/mautrix-meta -c $tmp/co/bridge/meta/config.yaml"
    theirs="$tmp/elsewhere/bridge/bin/mautrix-meta -c config.yaml"
    for c in "$ours" "$theirs" "python -m synapse.app.homeserver -c $tmp/co/bridge/synapse/homeserver.yaml"; do
      (nohup bash -c "exec -a '$c' sleep 60" >/dev/null 2>&1 &)
    done
    sleep 0.5
    out=$(zsh "$tmp/co/aio-messenger" --stop 2>&1) || { echo "--stop failed: $out"; exit 1; }
    running() { ps -axo command= | grep -F -- "$1" | grep -qv grep; }
    if running "$ours" || running "synapse.app.homeserver -c $tmp/co/"; then
      echo "--stop left this checkout's services running: $out"; exit 1
    fi
    running "$theirs" || { echo "--stop killed a bridge from another folder: $out"; exit 1; }
    pkill -f "$tmp/elsewhere" 2>/dev/null || true
    rm -rf "$tmp"
  fi
else
  echo "skipped: zsh not found"
fi

printf '\nall checks passed\n'
