#!/usr/bin/env bash
# Smoke check of the staging console chat (staging-e2e-session D8).
#
# 1. Inside the Lima VM (where staging's database is): `agentsd testing
#    setup` and one session per test account, written to an env file
#    readable only by you.
# 2. On this machine: the `staging_smoke` example against the console.
# 3. Always at the end: `agentsd testing revoke`.
#
# Needs `[testing] cli_sessions = true` in the staging configuration.
# Overrides (environment):
#   AGENTS_VM            Lima instance            (default agents-linux)
#   AGENTS_STAGING_CONFIG staging configuration    (default data/agents.dev-line.toml)
#   AGENTSD_VM_BIN       agentsd inside the VM    (default $HOME/target/debug/agentsd)
#   E2E_BASE             where the console is     (default http://127.0.0.1:18090)
#   E2E_ORIGIN           the platform public_url  (required; may be set in
#                        ~/.config/agentsd/deploy.env)
#   E2E_TIMEOUT_SECS     longest wait per reply   (default 120)
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
vm="${AGENTS_VM:-agents-linux}"
config="${AGENTS_STAGING_CONFIG:-$repo/data/agents.dev-line.toml}"
bin="${AGENTSD_VM_BIN:-\$HOME/target/debug/agentsd}"
base="${E2E_BASE:-http://127.0.0.1:18090}"
deploy_env="${DEPLOY_ENV:-${XDG_CONFIG_HOME:-$HOME/.config}/agentsd/deploy.env}"
origin="${E2E_ORIGIN:-}"
if [ -z "$origin" ] && [ -f "$deploy_env" ]; then
  # shellcheck disable=SC1090
  origin="$(. "$deploy_env" && printf '%s' "${E2E_ORIGIN:-}")"
fi
[ -n "$origin" ] || { echo "staging-smoke: E2E_ORIGIN is not set (environment or $deploy_env)" >&2; exit 1; }
timeout="${E2E_TIMEOUT_SECS:-120}"
env_file="$repo/data/e2e.env"

in_vm() {
  limactl shell "$vm" -- bash -lc "$1"
}

revoke() {
  in_vm "$bin --config '$config' testing revoke" >/dev/null || \
    echo "staging-smoke: warning: could not revoke the test sessions" >&2
  rm -f "$env_file"
}

umask 077
in_vm "$bin --config '$config' testing setup && \
  for who in t_e2e_owner t_e2e_admin t_e2e_outsider; do \
    $bin --config '$config' testing session --as \$who; \
  done" >"$env_file"
trap revoke EXIT

set -a
# shellcheck disable=SC1090
. "$env_file"
set +a

cd "$repo"
cargo run -q -p agentsd --example staging_smoke -- \
  --base "$base" --origin "$origin" --timeout-secs "$timeout"
