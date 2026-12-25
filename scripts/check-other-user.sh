#!/usr/bin/env bash
# gvisor-sandbox 3.4: show that another, unprivileged host user cannot list,
# read or write tenant workspaces the platform created.
#
# 1. creates the system user `agents-other` (no home, no login shell, not
#    in the docker group) if it does not exist (needs sudo);
# 2. runs the automated test `host_other_user` with AGENTS_TEST_OTHER_USER
#    set, which prepares a workspace with the platform's own code, opens up
#    data_dir itself (0755) and tries `ls` / `cat` / `touch` / `mkdir` /
#    `rm` as that user through `sudo -n -u`;
#
# On macOS (or any non-Linux host) the script re-runs itself in the Lima VM
# (default `agents-linux`), whose mount shows the repository at the same
# path.
#
# Usage: scripts/check-other-user.sh
# Env:   OTHER_USER (default agents-other), LIMA_VM, LIMACTL
set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
  VM="${LIMA_VM:-agents-linux}"
  LIMACTL="${LIMACTL:-limactl}"
  SCRIPT="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
  exec "$LIMACTL" shell "$VM" -- bash -l "$SCRIPT"
fi

OTHER="${OTHER_USER:-agents-other}"
REPO="$(cd "$(dirname "$0")/.." && pwd)"
log() { printf '[check-other-user] %s\n' "$*"; }

if ! id -u "$OTHER" >/dev/null 2>&1; then
  log "creating system user $OTHER"
  sudo useradd --system --no-create-home --shell /usr/sbin/nologin "$OTHER"
fi
log "$OTHER: $(id "$OTHER")"
if id -nG "$OTHER" | tr ' ' '\n' | grep -qx docker; then
  log "ERROR: $OTHER is in the docker group (that is root-equivalent)"
  exit 1
fi

log "running the automated test as $(id -un), probing as $OTHER"
cd "$REPO"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/target}"
out="$(AGENTS_TEST_OTHER_USER="$OTHER" cargo test -q -p agents-sandbox \
  --test host_other_user -- --nocapture 2>&1)" || { echo "$out"; exit 1; }
grep -E "checked|test result|SKIPPED|panicked|could run" <<<"$out"
grep -q "all denied" <<<"$out" || { log "ERROR: the test did not run"; exit 1; }

log "OK: $OTHER cannot access tenant workspaces"
