#!/usr/bin/env bash
# Run the workspace tests on a native Linux Docker engine inside a Lima VM.
# VM-based engines (Docker Desktop, OrbStack) do not exercise the Linux-only
# paths: network isolation, uid mapping, OOM handling.
#
# One-time setup (see docs/sandbox.md):
#   limactl create --name agents-linux --cpus 4 --memory 8 \
#     --mount "$PWD:w" template:docker-rootful
#   limactl start agents-linux
#   limactl shell agents-linux -- bash -lc 'sudo usermod -aG docker $USER;
#     curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal'
#   limactl shell agents-linux -- sg docker -c "docker build -t agents-tools:dev images/tools"
#   scripts/gvisor-install.sh    # gVisor (runsc) registered with the VM's Docker
#
# The Docker tests start their sandboxes with the runtime named by
# AGENTS_TEST_RUNTIME; this script sets it to runsc (gVisor) in the VM unless
# it is already set, e.g. AGENTS_TEST_RUNTIME=runc scripts/test-linux.sh.
#
# scripts/check-other-user.sh creates the unprivileged user `agents-other`;
# when it exists, AGENTS_TEST_OTHER_USER is set for the host-permission test.
#
# AGENTS_TEST_EGRESS_FIREWALL=1 enables the egress firewall test
# (crates/sandbox/tests/egress_firewall.rs): it adds two addresses to the
# VM's lo, installs scripts/egress-firewall.sh for its own test network with
# sudo and removes both again at the end, leaving the VM as it was.
#
# AGENTS_TEST_REQUIRE_DOCKER=1 makes the sandbox Docker tests fail instead of
# skipping when no engine answers (CI skips them by pointing DOCKER_HOST at a
# missing socket), so the gVisor isolation tests never pass silently here.
#
# Usage: scripts/test-linux.sh [cargo test args...]
set -euo pipefail
VM="${LIMA_VM:-agents-linux}"
LIMACTL="${LIMACTL:-limactl}"
REPO="$(cd "$(dirname "$0")/.." && pwd)"
RUNTIME="${AGENTS_TEST_RUNTIME:-runsc}"
# When the VM has the unprivileged user `agents-other` (created by
# scripts/check-other-user.sh), the host-permission test probes as it.
exec "$LIMACTL" shell "$VM" -- bash -lc \
  "cd '$REPO' && export CARGO_TARGET_DIR=\$HOME/target AGENTS_TEST_RUNTIME='$RUNTIME' \
     AGENTS_TEST_EGRESS_FIREWALL=1 AGENTS_TEST_REQUIRE_DOCKER=1 && \
   if id -u agents-other >/dev/null 2>&1; then export AGENTS_TEST_OTHER_USER=agents-other; fi && \
   sg docker -c 'cargo test --workspace $*'"
