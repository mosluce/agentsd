#!/usr/bin/env bash
# gvisor-sandbox design D3, root mode: run the root-only Docker test
# `root_mode_docker` as root, once per runtime. The test binary is built as
# the normal user (so the target directory stays owned by that user) and
# only executed under sudo.
#
# On macOS (or any non-Linux host) the script re-runs itself in the Lima VM
# (default `agents-linux`), whose mount shows the repository at the same
# path.
#
# Usage: scripts/check-root-mode.sh
# Env:   RUNTIMES (default "runsc runc"), LIMA_VM, LIMACTL
set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
  VM="${LIMA_VM:-agents-linux}"
  LIMACTL="${LIMACTL:-limactl}"
  SCRIPT="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
  exec "$LIMACTL" shell "$VM" -- bash -l "$SCRIPT"
fi

REPO="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/target}"
log() { printf '[check-root-mode] %s\n' "$*"; }

bin="$(cargo test -q -p agentsd --test root_mode_docker --no-run --message-format=json 2>/dev/null \
  | grep -o '"executable":"[^"]*root_mode_docker[^"]*"' | head -n1 | cut -d'"' -f4)"
[[ -x "$bin" ]] || { log "ERROR: cannot build the test binary"; exit 1; }

# Attachment writes into a workspace a running sandbox can modify (planted
# or swapped symlinks, ownership hand-over), as root.
host="$(cargo test -q -p agentsd --test acceptance_gv2_host_access --no-run --message-format=json 2>/dev/null \
  | grep -o '"executable":"[^"]*acceptance_gv2_host_access[^"]*"' | head -n1 | cut -d'"' -f4)"
[[ -x "$host" ]] || { log "ERROR: cannot build the host-access test binary"; exit 1; }

lib="$(cargo test -q -p agents-sandbox --lib --no-run --message-format=json 2>/dev/null \
  | grep -o '"executable":"[^"]*agents_sandbox-[^"]*"' | head -n1 | cut -d'"' -f4)"
[[ -x "$lib" ]] || { log "ERROR: cannot build the sandbox unit tests"; exit 1; }
log "sandbox unit tests (identity / chown paths) as root"
out="$(sudo "$lib" identity 2>&1)" || { echo "$out"; exit 1; }
grep -E "test result" <<<"$out"

for rt in ${RUNTIMES:-runsc runc}; do
  log "runtime $rt: running $bin as root"
  out="$(sudo AGENTS_TEST_RUNTIME="$rt" "$bin" --nocapture 2>&1)" || { echo "$out"; exit 1; }
  grep -E "root mode verified|SKIPPED|test result" <<<"$out"
  grep -q "root mode verified" <<<"$out" || { log "ERROR: the test did not run"; exit 1; }
  log "runtime $rt: running $host as root"
  out="$(sudo AGENTS_TEST_RUNTIME="$rt" "$host" --nocapture 2>&1)" || { echo "$out"; exit 1; }
  grep -E "SKIPPED|test result" <<<"$out"
  if grep -q "SKIPPED" <<<"$out"; then log "ERROR: host-access tests skipped"; exit 1; fi
done
log "OK"
