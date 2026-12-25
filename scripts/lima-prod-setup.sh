#!/usr/bin/env bash
# Provision a production agents-hosting host inside a Lima VM (default
# `agents-prod`), following docs/deployment.md "方式 A". Idempotent: safe to
# re-run after pulling new code (it rebuilds and reinstalls the binary).
#
# Run on the Mac:   scripts/lima-prod-setup.sh
# Env:  LIMA_VM (default agents-prod), LIMACTL (default limactl)
#
# What it does inside the VM:
#   - build deps, rustup (for the lima user), sqlite3, cloudflared
#   - runs scripts/security-audit.sh (cargo-deny; needs `cargo install
#     cargo-deny --locked` in the VM once; AGENTS_SKIP_AUDIT=1 bypasses)
#   - builds agentsd (release, target dir in the VM's home, never the repo)
#     and installs it to /usr/local/bin
#   - builds the tool image agents-tools:dev
#   - system user `agents` (nologin, docker group), /var/lib/agents/data 0700
#   - /etc/agents/agents.env with freshly generated AGENTS_MASTER_KEY /
#     AGENTS_LINK_SIGNING_KEY if the file does not exist yet (values are
#     never printed). DISCORD_CLIENT_SECRET and AWS credentials are added
#     by the operator (see the printed next steps).
#   - systemd units: agents-egress-firewall, agentsd, agents-ingress, cloudflared (tunnel
#     token from /etc/agents/cloudflared.token), daily SQLite backup timer
#   - does NOT start agentsd/cloudflared until the operator has put the
#     remaining secrets in place (it prints what is missing)
set -euo pipefail

if [ "$(uname -s)" = "Darwin" ]; then
  VM="${LIMA_VM:-agents-prod}"
  LIMACTL="${LIMACTL:-limactl}"
  SCRIPT="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
  exec "$LIMACTL" shell "$VM" -- bash "$SCRIPT"
fi

REPO="$(cd "$(dirname "$0")/.." && pwd)"
log() { printf '[prod-setup] %s\n' "$*"; }

log "packages"
sudo apt-get update -qq
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq \
  build-essential pkg-config sqlite3 curl ca-certificates iptables >/dev/null

if ! command -v cloudflared >/dev/null; then
  log "cloudflared (official apt repository)"
  sudo install -d -m 0755 /usr/share/keyrings
  curl -fsSL https://pkg.cloudflare.com/cloudflare-main.gpg \
    | sudo tee /usr/share/keyrings/cloudflare-main.gpg >/dev/null
  echo "deb [signed-by=/usr/share/keyrings/cloudflare-main.gpg] https://pkg.cloudflare.com/cloudflared any main" \
    | sudo tee /etc/apt/sources.list.d/cloudflared.list >/dev/null
  sudo apt-get update -qq
  sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq cloudflared >/dev/null
fi

if ! command -v cargo >/dev/null && [ ! -x "$HOME/.cargo/bin/cargo" ]; then
  log "rustup"
  curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal >/dev/null
fi
export PATH="$HOME/.cargo/bin:$PATH"

log "supply-chain audit (cargo-deny; AGENTS_SKIP_AUDIT=1 to bypass in an emergency)"
"$REPO/scripts/security-audit.sh" || { log "audit failed: aborting deploy"; exit 1; }

log "build agentsd (release)"
export CARGO_TARGET_DIR="$HOME/target-prod"
(cd "$REPO" && cargo build --release -q -p agentsd)
sudo install -m 0755 "$CARGO_TARGET_DIR/release/agentsd" /usr/local/bin/agentsd

log "build tool image"
sudo docker build -q -t agents-tools:dev "$REPO/images/tools" >/dev/null

log "platform account and directories"
id agents >/dev/null 2>&1 || sudo useradd --system --create-home --home-dir /var/lib/agents \
  --shell /usr/sbin/nologin agents
sudo usermod -aG docker agents
sudo install -d -m 0700 -o agents -g agents /var/lib/agents /var/lib/agents/data
sudo install -d -m 0750 -o root -g agents /etc/agents
sudo install -d -m 0700 -o agents -g agents /var/backups/agents
sudo install -D -m 0755 "$REPO/scripts/egress-firewall.sh" /usr/local/lib/agents/egress-firewall.sh

# /etc/agents is 0750 root:agents: test as root, or an existing env file
# looks missing and its secrets would be regenerated (and lost).
if ! sudo test -e /etc/agents/agents.env; then
  log "generating platform secrets (not printed)"
  umask 077
  {
    printf 'AGENTS_MASTER_KEY=%s\n' "$(openssl rand -base64 32)"
    printf 'AGENTS_LINK_SIGNING_KEY=%s\n' "$(openssl rand -base64 32)"
    printf 'AWS_SHARED_CREDENTIALS_FILE=/etc/agents/aws-credentials\n'
    printf 'AWS_PROFILE=default\n'
  } | sudo sh -c 'cat > /etc/agents/agents.env'
  sudo chown agents:agents /etc/agents/agents.env
  sudo chmod 0600 /etc/agents/agents.env
fi

log "systemd units"
sudo tee /etc/systemd/system/agents-egress-firewall.service >/dev/null <<'UNIT'
[Unit]
Description=agents-hosting egress firewall
After=docker.service network-online.target
Requires=docker.service
Before=agentsd.service
PartOf=docker.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/lib/agents/egress-firewall.sh
ExecStop=/usr/local/lib/agents/egress-firewall.sh --remove

[Install]
WantedBy=multi-user.target
UNIT

sudo tee /etc/systemd/system/agentsd.service >/dev/null <<'UNIT'
[Unit]
Description=agents-hosting platform
After=docker.service network-online.target agents-egress-firewall.service
Requires=docker.service agents-egress-firewall.service

[Service]
User=agents
Group=agents
SupplementaryGroups=docker
WorkingDirectory=/var/lib/agents
EnvironmentFile=/etc/agents/agents.env
ExecStart=/usr/local/bin/agentsd --config /etc/agents/agents.toml run
Restart=on-failure
RestartSec=5
TimeoutStopSec=660
KillMode=mixed
# systemd sandboxing (docs/deployment.md "systemd sandboxing"). The docker
# group is still root-equivalent; this only limits agentsd itself.
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=/var/lib/agents
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
RestrictNamespaces=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
SystemCallArchitectures=native
SystemCallFilter=@system-service
CapabilityBoundingSet=
AmbientCapabilities=
UMask=0077

[Install]
WantedBy=multi-user.target
UNIT

sudo tee /etc/systemd/system/agents-ingress.service >/dev/null <<'UNIT'
[Unit]
Description=agents-hosting inbound ingress (Discord gateways + LINE webhook)
After=network-online.target agentsd.service
Wants=network-online.target

[Service]
User=agents
Group=agents
WorkingDirectory=/var/lib/agents
EnvironmentFile=/etc/agents/agents.env
ExecStart=/usr/local/bin/agentsd --config /etc/agents/agents.toml ingress
Restart=always
RestartSec=5
TimeoutStopSec=15
# Same systemd sandboxing as agentsd.service, minus the docker group (the
# ingress never talks to docker).
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=/var/lib/agents
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
RestrictNamespaces=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
SystemCallArchitectures=native
SystemCallFilter=@system-service
CapabilityBoundingSet=
AmbientCapabilities=
UMask=0077

[Install]
WantedBy=multi-user.target
UNIT

sudo tee /etc/systemd/system/agents-cloudflared.service >/dev/null <<'UNIT'
[Unit]
Description=Cloudflare Tunnel for agents-hosting
After=network-online.target agentsd.service
Wants=network-online.target

[Service]
ExecStart=/usr/bin/cloudflared tunnel --no-autoupdate run --token-file ${CREDENTIALS_DIRECTORY}/token
Restart=on-failure
RestartSec=5
DynamicUser=yes
LoadCredential=token:/etc/agents/cloudflared.token

[Install]
WantedBy=multi-user.target
UNIT

sudo tee /usr/local/lib/agents/backup.sh >/dev/null <<'SH'
#!/usr/bin/env bash
# Daily consistent backup of the platform database and workspaces; keeps 14.
set -euo pipefail
DATA=/var/lib/agents/data
OUT=/var/backups/agents
STAMP=$(date -u +%Y%m%dT%H%M%SZ)
umask 077
sqlite3 "$DATA/agents.db" ".backup '$OUT/agents-$STAMP.db'"
tar -C "$DATA" --exclude=agents.db --exclude='agents.db-*' -czf "$OUT/workspaces-$STAMP.tar.gz" .
ls -1t "$OUT"/agents-*.db 2>/dev/null | tail -n +15 | xargs -r rm -f
ls -1t "$OUT"/workspaces-*.tar.gz 2>/dev/null | tail -n +15 | xargs -r rm -f
SH
sudo chmod 0755 /usr/local/lib/agents/backup.sh

sudo tee /etc/systemd/system/agents-backup.service >/dev/null <<'UNIT'
[Unit]
Description=agents-hosting daily backup

[Service]
Type=oneshot
User=agents
Group=agents
ExecStart=/usr/local/lib/agents/backup.sh
UNIT
sudo tee /etc/systemd/system/agents-backup.timer >/dev/null <<'UNIT'
[Unit]
Description=agents-hosting daily backup

[Timer]
OnCalendar=*-*-* 18:30:00
Persistent=true

[Install]
WantedBy=timers.target
UNIT

sudo systemctl daemon-reload
sudo systemctl enable --now agents-egress-firewall >/dev/null
sudo systemctl enable agentsd agents-ingress agents-cloudflared >/dev/null
sudo systemctl enable --now agents-backup.timer >/dev/null
sudo /usr/local/lib/agents/egress-firewall.sh --check

log "status of operator-provided files"
missing=0
for f in /etc/agents/agents.toml /etc/agents/aws-credentials /etc/agents/cloudflared.token; do
  if sudo test -s "$f"; then log "ok: $f"; else log "MISSING: $f"; missing=1; fi
done
if sudo grep -q '^DISCORD_CLIENT_SECRET=.' /etc/agents/agents.env; then
  log "ok: DISCORD_CLIENT_SECRET in /etc/agents/agents.env"
else
  log "MISSING: DISCORD_CLIENT_SECRET in /etc/agents/agents.env"; missing=1
fi
if [ "$missing" = 0 ]; then
  sudo systemctl restart agentsd
  sudo systemctl restart agents-cloudflared
  log "agentsd and cloudflared (re)started"
  # The ingress only runs when [ingress] mode = "external"; in embedded mode
  # agentsd owns the Discord gateways and the LINE webhook, so a second
  # process would double-connect. Leave it stopped (and log why) otherwise.
  if sudo awk '
      /^[[:space:]]*\[/ { in_ingress = ($0 ~ /^[[:space:]]*\[ingress\][[:space:]]*(#.*)?$/) }
      in_ingress && /^[[:space:]]*mode[[:space:]]*=[[:space:]]*"external"/ { found = 1 }
      END { exit !found }' /etc/agents/agents.toml; then
    sudo systemctl restart agents-ingress
    log "agents-ingress (re)started ([ingress] mode = \"external\")"
  else
    sudo systemctl stop agents-ingress 2>/dev/null || true
    log "agents-ingress left stopped: no [ingress] mode = \"external\" in /etc/agents/agents.toml"
  fi
else
  log "agentsd/cloudflared not started until the missing files are in place"
fi
