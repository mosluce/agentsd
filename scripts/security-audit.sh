#!/usr/bin/env bash
# Supply-chain audit: RustSec advisories, yanked crates, sources, bans, licenses
# (policy in deny.toml). Run before building a release / deploying.
# Escape hatch for emergency fixes: AGENTS_SKIP_AUDIT=1 (loud warning, exit 0).
set -euo pipefail

if [ "${AGENTS_SKIP_AUDIT:-}" = "1" ]; then
  echo "!!! WARNING: AGENTS_SKIP_AUDIT=1 - supply-chain audit SKIPPED. !!!" >&2
  echo "!!! Dependencies were NOT checked for advisories, yanked crates or licenses. !!!" >&2
  exit 0
fi

export PATH="$HOME/.cargo/bin:$PATH"
if ! cargo deny --version >/dev/null 2>&1; then
  echo "security-audit: cargo-deny is not installed." >&2
  echo "  install it with: cargo install cargo-deny --locked" >&2
  echo "  (emergency only: AGENTS_SKIP_AUDIT=1 to skip)" >&2
  exit 1
fi

cd "$(dirname "$0")/.."
cargo deny check advisories sources bans licenses
echo "security-audit: ok"
