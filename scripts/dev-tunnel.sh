#!/usr/bin/env bash
# Expose the local agentsd web listener through Cloudflare for testing
# (Google OAuth callback and Picker need a public HTTPS URL).
#
#   scripts/dev-tunnel.sh            # named tunnel if the token file exists, else a quick tunnel
#   scripts/dev-tunnel.sh --quick    # always a trycloudflare.com quick tunnel
#
# Named tunnel: put the tunnel token in $CLOUDFLARED_TOKEN_FILE
# (default ~/.cloudflared/agents-dev.token, chmod 600) and configure the
# tunnel's public hostname in the Cloudflare dashboard to http://localhost:<port>.
# The token is passed to cloudflared by file and never printed.
#
# Quick tunnel: the URL changes on every start; this script writes it to
# `public_url` in $AGENTS_CONFIG (default ./agents.toml) so restart agentsd after.
set -euo pipefail

CLOUDFLARED="${CLOUDFLARED:-$(command -v cloudflared || echo "$HOME/.local/bin/cloudflared")}"
TOKEN_FILE="${CLOUDFLARED_TOKEN_FILE:-$HOME/.cloudflared/agents-dev.token}"
CONFIG="${AGENTS_CONFIG:-agents.toml}"
LOCAL_URL="${LOCAL_URL:-http://localhost:8080}"

if [[ ! -x "$CLOUDFLARED" ]]; then
  echo "cloudflared not found; install it or set CLOUDFLARED=/path/to/cloudflared" >&2
  exit 1
fi

print_google_values() {
  local url="$1"
  cat <<EOF

Google Cloud Console values for $url:
  Authorized JavaScript origins : $url
  Authorized redirect URIs      : $url/drive/callback
  API key website restriction   : $url/*
EOF
}

set_public_url() {
  local url="$1"
  if [[ -f "$CONFIG" ]] && grep -q '^public_url' "$CONFIG"; then
    local tmp
    tmp="$(mktemp)"
    sed "s#^public_url *=.*#public_url = \"$url\"#" "$CONFIG" >"$tmp" && cat "$tmp" >"$CONFIG" && rm -f "$tmp"
    echo "Set public_url = \"$url\" in $CONFIG (restart agentsd to apply)."
  else
    echo "Set public_url = \"$url\" in your config and restart agentsd."
  fi
}

if [[ "${1:-}" != "--quick" && -s "$TOKEN_FILE" ]]; then
  echo "Starting named tunnel (token from $TOKEN_FILE)."
  echo "The public hostname is the one configured for this tunnel in the Cloudflare dashboard."
  exec "$CLOUDFLARED" tunnel --no-autoupdate run --token-file "$TOKEN_FILE"
fi

if [[ "${1:-}" != "--quick" && -e "$TOKEN_FILE" ]]; then
  echo "Note: $TOKEN_FILE is empty; falling back to a quick tunnel." >&2
fi

echo "Starting quick tunnel to $LOCAL_URL ..."
LOG="$(mktemp)"
"$CLOUDFLARED" tunnel --no-autoupdate --url "$LOCAL_URL" >"$LOG" 2>&1 &
PID=$!
trap 'kill $PID 2>/dev/null; rm -f "$LOG"' EXIT INT TERM

URL=
for _ in $(seq 1 60); do
  URL="$(grep -oE 'https://[a-z0-9-]+\.trycloudflare\.com' "$LOG" | head -1 || true)"
  [[ -n "$URL" ]] && break
  kill -0 "$PID" 2>/dev/null || { cat "$LOG" >&2; exit 1; }
  sleep 1
done
if [[ -z "$URL" ]]; then
  echo "Timed out waiting for the quick tunnel URL:" >&2
  cat "$LOG" >&2
  exit 1
fi

echo "Quick tunnel: $URL"
set_public_url "$URL"
print_google_values "$URL"
echo
echo "Tunnel running; press Ctrl-C to stop."
wait "$PID"
