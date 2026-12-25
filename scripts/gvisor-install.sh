#!/usr/bin/env bash
# Install gVisor (runsc) and register it as a Docker runtime.
# Idempotent: every step is skipped when it is already done.
#
# On macOS (or any non-Linux host) the script re-runs itself inside the Lima
# VM (default `agents-linux`, see scripts/test-linux.sh), whose mount shows
# the repository at the same path. On a Debian / Ubuntu host with Docker it
# runs directly (needs sudo).
#
# Steps (gvisor-sandbox design D2):
#   1. gVisor's official apt repository (signed; key from gvisor.dev) and
#      the `runsc` package;
#   2. `runsc install` (adds `runsc` to /etc/docker/daemon.json) and a
#      Docker restart, only when `docker info` does not list runsc yet;
#   3. checks: `docker info` lists runsc and, when the tool image is present
#      locally, `dmesg` in a runsc container shows gVisor's kernel log.
#      Nothing is pulled.
#
# Usage: scripts/gvisor-install.sh
# Env:   LIMA_VM (default agents-linux), LIMACTL (default limactl),
#        TOOL_IMAGE (default agents-tools:dev, used by the check only)
set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
  VM="${LIMA_VM:-agents-linux}"
  LIMACTL="${LIMACTL:-limactl}"
  SCRIPT="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
  exec "$LIMACTL" shell "$VM" -- bash "$SCRIPT"
fi

TOOL_IMAGE="${TOOL_IMAGE:-agents-tools:dev}"
KEYRING=/usr/share/keyrings/gvisor-archive-keyring.gpg
SOURCES=/etc/apt/sources.list.d/gvisor.list

log() { printf '[gvisor-install] %s\n' "$*"; }

runsc_registered() {
  sudo docker info --format '{{range $name, $_ := .Runtimes}}{{$name}} {{end}}' \
    | tr ' ' '\n' | grep -qx runsc
}

# 1. apt repository and package.
if ! command -v runsc >/dev/null 2>&1; then
  log "installing gVisor from the official apt repository"
  export DEBIAN_FRONTEND=noninteractive
  sudo apt-get update -qq
  sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq ca-certificates curl gnupg >/dev/null
  if [[ ! -s "$KEYRING" ]]; then
    curl -fsSL https://gvisor.dev/archive.key | sudo gpg --batch --yes --dearmor -o "$KEYRING"
  fi
  arch="$(dpkg --print-architecture)"
  line="deb [arch=${arch} signed-by=${KEYRING}] https://storage.googleapis.com/gvisor/releases release main"
  if [[ "$(cat "$SOURCES" 2>/dev/null)" != "$line" ]]; then
    echo "$line" | sudo tee "$SOURCES" >/dev/null
  fi
  sudo apt-get update -qq
  sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq runsc >/dev/null
else
  log "runsc already installed: $(command -v runsc)"
fi
runsc --version | head -n1

# 2. Register with Docker.
if runsc_registered; then
  log "Docker already lists the runsc runtime"
else
  log "registering runsc with Docker (runsc install) and restarting Docker"
  sudo runsc install
  sudo systemctl restart docker
  for _ in $(seq 1 30); do
    sudo docker info >/dev/null 2>&1 && break
    sleep 1
  done
fi

# 3. Checks.
if ! runsc_registered; then
  log "ERROR: docker info does not list runsc after installation"
  exit 1
fi
log "OK: docker info lists runsc"
if sudo docker image inspect "$TOOL_IMAGE" >/dev/null 2>&1; then
  if sudo docker run --rm --runtime=runsc --network=none "$TOOL_IMAGE" dmesg 2>&1 | grep -q gVisor; then
    log "OK: a runsc container of $TOOL_IMAGE sees gVisor's kernel"
  else
    log "ERROR: dmesg in a runsc container does not mention gVisor"
    exit 1
  fi
else
  log "skipping the container check: $TOOL_IMAGE is not present (nothing is pulled)"
fi
