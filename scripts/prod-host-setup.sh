#!/usr/bin/env bash
# Provision the production host (prod-to-vps design D2, D5, D6).
# Runs on the host (Ubuntu 26.04) as a sudo user (e.g. `deploy`, after
# scripts/vps-bootstrap.sh); re-executes itself with sudo. Idempotent: files
# are only rewritten when their content changes, and a second run reports
# "no changes".
#
# It never compiles anything and never generates secrets: binaries are
# installed by scripts/deploy-prod.sh from the release workflow, and the
# platform secrets come from the old host (or Bitwarden).
#
# Copy the scripts to the host and run it there, e.g.:
#   git archive origin/main scripts | ssh prod.example.com \
#     'rm -rf ~/agents-setup && mkdir -p ~/agents-setup && tar -x -C ~/agents-setup'
#   ssh prod.example.com ~/agents-setup/scripts/prod-host-setup.sh
#
# Options:
#   --enable-services   also `systemctl enable` agentsd and agents-cloudflared
#                       (and agents-ingress with [ingress] mode = "external")
#                       (boot start). Only after the cutover: before it, a
#                       started tunnel connector would take traffic from the
#                       old host. The script itself never starts either one.
# Env:
#   DOCKER_SOURCE=official|ubuntu   Docker from download.docker.com (default,
#                                   docker-ce) or Ubuntu's docker.io package
#
# What it does:
#   - packages: sqlite3, curl, ca-certificates, gnupg, iptables, age, rclone
#   - Docker Engine, gVisor (scripts/gvisor-install.sh), cloudflared (apt)
#   - system user `agents` (nologin, docker group); /var/lib/agents{,/data,
#     /preflight} 0700, /etc/agents 0750 root:agents, /var/backups/agents
#     0700, /opt/agents/releases (release layout of deploy-prod.sh)
#   - aborts here when /etc/agents/agents.env is missing (no key generation:
#     a fresh key would make the migrated credentials undecryptable)
#   - /usr/local/lib/agents/{egress-firewall.sh,backup.sh}
#   - systemd units: agents-egress-firewall (enabled + started), agentsd,
#     agents-ingress ([ingress] mode = "external"),
#     agents-cloudflared (`--protocol http2`), agents-backup.timer (daily,
#     local + off-site workspaces), agents-backup-db.timer (every 15 min,
#     off-site DB); both timers enabled
#   - reports which operator-provided files are still missing
set -euo pipefail

ENABLE_SERVICES=0
for arg in "$@"; do
  case "$arg" in
    --enable-services) ENABLE_SERVICES=1 ;;
    -h|--help) sed -n '2,42p' "$0"; exit 0 ;;
    *) echo "unknown argument: $arg (see --help)" >&2; exit 2 ;;
  esac
done

log() { printf '[prod-host-setup] %s\n' "$*"; }
die() { printf '[prod-host-setup] ERROR: %s\n' "$*" >&2; exit 1; }

[ "$(uname -s)" = "Linux" ] || die "run this on the production host (Linux), not on $(uname -s)"
if [ "$(id -u)" != 0 ]; then
  exec sudo -n -E bash "$0" "$@"
fi

REPO="$(cd "$(dirname "$0")/.." && pwd)"
for f in scripts/egress-firewall.sh scripts/gvisor-install.sh scripts/prod-backup.sh; do
  [ -f "$REPO/$f" ] || die "missing $REPO/$f (copy the whole scripts/ directory)"
done

# shellcheck disable=SC1091
. /etc/os-release
if [ "${ID:-}" != ubuntu ] || [ "${VERSION_ID:-}" != "26.04" ]; then
  log "WARNING: tested on Ubuntu 26.04; this is ${PRETTY_NAME:-unknown}"
fi

CHANGES=0
changed() { CHANGES=$((CHANGES + 1)); log "changed: $*"; }

# put_file MODE OWNER:GROUP PATH < content: (re)writes PATH only when the
# content, mode or owner differ. Returns 0 when something changed.
put_file() {
  local mode="$1" owner="$2" path="$3" tmp
  tmp="$(mktemp)"
  cat > "$tmp"
  if [ -f "$path" ] && cmp -s "$tmp" "$path" \
    && [ "$(stat -c '%a %U:%G' "$path")" = "${mode#0} $owner" ]; then
    rm -f "$tmp"
    return 1
  fi
  install -D -m "$mode" -o "${owner%%:*}" -g "${owner##*:}" "$tmp" "$path"
  rm -f "$tmp"
  changed "$path"
  return 0
}

# ensure_dir MODE OWNER:GROUP PATH
ensure_dir() {
  local mode="$1" owner="$2" path="$3"
  if [ -d "$path" ] && [ "$(stat -c '%a %U:%G' "$path")" = "${mode#0} $owner" ]; then
    return 0
  fi
  install -d -m "$mode" -o "${owner%%:*}" -g "${owner##*:}" "$path"
  changed "$path/"
}

pkg_missing() {
  local p
  for p in "$@"; do
    dpkg-query -W -f='${Status}' "$p" 2>/dev/null | grep -q 'install ok installed' || echo "$p"
  done
}

apt_install() {
  local missing
  missing="$(pkg_missing "$@" | tr '\n' ' ')"
  [ -n "${missing// /}" ] || return 0
  log "apt install: $missing"
  apt-get update -qq
  # shellcheck disable=SC2086
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq $missing >/dev/null
  changed "packages $missing"
}

# 1. Packages.
log "packages"
apt_install sqlite3 curl ca-certificates gnupg iptables age rclone git

# 2. Docker Engine.
if ! command -v docker >/dev/null 2>&1; then
  case "${DOCKER_SOURCE:-official}" in
    official)
      log "Docker Engine (download.docker.com)"
      install -d -m 0755 /etc/apt/keyrings
      if [ ! -s /etc/apt/keyrings/docker.asc ]; then
        curl -fsSL https://download.docker.com/linux/ubuntu/gpg -o /etc/apt/keyrings/docker.asc
        chmod 0644 /etc/apt/keyrings/docker.asc
      fi
      line="deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/ubuntu ${VERSION_CODENAME:?} stable"
      put_file 0644 root:root /etc/apt/sources.list.d/docker.list <<<"$line" || true
      if ! apt-get update -qq; then
        # Leave apt usable for the DOCKER_SOURCE=ubuntu retry.
        rm -f /etc/apt/sources.list.d/docker.list
        die "apt-get update failed (does download.docker.com serve '${VERSION_CODENAME}'? retry with DOCKER_SOURCE=ubuntu)"
      fi
      apt_install docker-ce docker-ce-cli containerd.io docker-buildx-plugin
      ;;
    ubuntu)
      log "Docker Engine (Ubuntu docker.io)"
      if [ -e /etc/apt/sources.list.d/docker.list ]; then
        rm -f /etc/apt/sources.list.d/docker.list
        apt-get update -qq
        changed "removed /etc/apt/sources.list.d/docker.list"
      fi
      apt_install docker.io docker-buildx
      ;;
    *) die "DOCKER_SOURCE must be official or ubuntu" ;;
  esac
fi
if ! systemctl is-enabled --quiet docker || ! systemctl is-active --quiet docker; then
  systemctl enable --now docker >/dev/null
  changed "docker.service enabled and started"
fi

# 3. gVisor (runsc registered with Docker; restarts Docker only on first
# registration).
log "gVisor"
if ! "$REPO/scripts/gvisor-install.sh"; then
  die "gVisor installation failed"
fi

# 4. cloudflared.
if ! command -v cloudflared >/dev/null 2>&1; then
  log "cloudflared (official apt repository)"
  install -d -m 0755 /usr/share/keyrings
  if [ ! -s /usr/share/keyrings/cloudflare-main.gpg ]; then
    curl -fsSL https://pkg.cloudflare.com/cloudflare-main.gpg -o /usr/share/keyrings/cloudflare-main.gpg
  fi
  line="deb [signed-by=/usr/share/keyrings/cloudflare-main.gpg] https://pkg.cloudflare.com/cloudflared any main"
  put_file 0644 root:root /etc/apt/sources.list.d/cloudflared.list <<<"$line" || true
  apt-get update -qq
  apt_install cloudflared
fi

# 5. Platform account and directories.
log "platform account and directories"
if ! id agents >/dev/null 2>&1; then
  useradd --system --create-home --home-dir /var/lib/agents --shell /usr/sbin/nologin agents
  changed "user agents"
fi
if ! id -nG agents | tr ' ' '\n' | grep -qx docker; then
  usermod -aG docker agents
  changed "agents added to group docker"
fi
ensure_dir 0700 agents:agents /var/lib/agents
ensure_dir 0700 agents:agents /var/lib/agents/data
ensure_dir 0700 agents:agents /var/lib/agents/preflight
ensure_dir 0750 root:agents /etc/agents
ensure_dir 0700 agents:agents /var/backups/agents
ensure_dir 0755 root:root /opt/agents
ensure_dir 0755 root:root /opt/agents/releases
ensure_dir 0755 root:root /usr/local/lib/agents

# /etc/agents is 0750 root:agents; this runs as root, so a missing file is
# really missing. Never generate keys here (design D2/D7).
if [ ! -e /etc/agents/agents.env ]; then
  cat >&2 <<'EOF'
[prod-host-setup] ERROR: /etc/agents/agents.env is missing.
  This script does not generate AGENTS_MASTER_KEY / AGENTS_LINK_SIGNING_KEY:
  copy agents.env from the current production host (0600, owner agents),
  compare the two keys' sha256 with the Bitwarden backup, then re-run.
EOF
  exit 1
fi

# 6. Scripts.
put_file 0755 root:root /usr/local/lib/agents/egress-firewall.sh < "$REPO/scripts/egress-firewall.sh" || true
put_file 0755 root:root /usr/local/lib/agents/backup.sh < "$REPO/scripts/prod-backup.sh" || true

# 7. systemd units.
log "systemd units"
UNITS_CHANGED=0
unit() { # unit NAME < content
  if put_file 0644 root:root "/etc/systemd/system/$1"; then UNITS_CHANGED=1; fi
}

unit agents-egress-firewall.service <<'UNIT'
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

# /usr/local/bin/agentsd -> /opt/agents/current/agentsd (deploy-prod.sh).
unit agentsd.service <<'UNIT'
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

# The receiver for [ingress] mode = "external" (docs/deployment.md "8. 拆成
# ingress 與 worker 兩個 service"): Discord gateways + the LINE webhook on [ingress] listen
# (127.0.0.1:8081), saved to the DB for agentsd. Same binary and sandboxing
# as agentsd, minus the docker group. Started by deploy-prod.sh, never by
# this script; unused in embedded mode.
unit agents-ingress.service <<'UNIT'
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

# http2 instead of QUIC (design D5): change the --protocol value to go back.
unit agents-cloudflared.service <<'UNIT'
[Unit]
Description=Cloudflare Tunnel for agents-hosting
After=network-online.target agentsd.service
Wants=network-online.target

[Service]
ExecStart=/usr/bin/cloudflared tunnel --no-autoupdate --protocol http2 run --token-file ${CREDENTIALS_DIRECTORY}/token
Restart=on-failure
RestartSec=5
DynamicUser=yes
LoadCredential=token:/etc/agents/cloudflared.token

[Install]
WantedBy=multi-user.target
UNIT

unit agents-backup.service <<'UNIT'
[Unit]
Description=agents-hosting daily backup (local + off-site workspaces)

[Service]
Type=oneshot
User=agents
Group=agents
ExecStart=/usr/local/lib/agents/backup.sh daily
UNIT

unit agents-backup.timer <<'UNIT'
[Unit]
Description=agents-hosting daily backup

[Timer]
OnCalendar=*-*-* 18:30:00
Persistent=true

[Install]
WantedBy=timers.target
UNIT

unit agents-backup-db.service <<'UNIT'
[Unit]
Description=agents-hosting off-site database backup (age-encrypted, R2)

[Service]
Type=oneshot
User=agents
Group=agents
ExecStart=/usr/local/lib/agents/backup.sh db
UNIT

unit agents-backup-db.timer <<'UNIT'
[Unit]
Description=agents-hosting off-site database backup every 15 minutes

[Timer]
OnCalendar=*:00/15
Persistent=true

[Install]
WantedBy=timers.target
UNIT

if [ "$UNITS_CHANGED" = 1 ]; then
  systemctl daemon-reload
fi

enable_now() {
  local u
  for u in "$@"; do
    if ! systemctl is-enabled --quiet "$u" || ! systemctl is-active --quiet "$u"; then
      systemctl enable --now "$u" >/dev/null 2>&1
      changed "$u enabled and started"
    fi
  done
}
enable_now agents-egress-firewall.service agents-backup.timer agents-backup-db.timer
/usr/local/lib/agents/egress-firewall.sh --check

# [ingress] mode = "external" in agents.toml: agents-ingress is used.
ingress_external() {
  awk '
    /^[[:space:]]*\[/ { in_ingress = ($0 ~ /^[[:space:]]*\[ingress\][[:space:]]*(#.*)?$/) }
    in_ingress && /^[[:space:]]*mode[[:space:]]*=[[:space:]]*"external"/ { found = 1 }
    END { exit !found }' /etc/agents/agents.toml 2>/dev/null
}
SERVICES="agentsd.service agents-cloudflared.service"
if ingress_external; then SERVICES="$SERVICES agents-ingress.service"; fi

if [ "$ENABLE_SERVICES" = 1 ]; then
  # shellcheck disable=SC2086
  for u in $SERVICES; do
    if ! systemctl is-enabled --quiet "$u"; then
      systemctl enable "$u" >/dev/null 2>&1
      changed "$u enabled (not started)"
    fi
  done
fi

if [ "$UNITS_CHANGED" = 1 ]; then
  for u in agentsd.service agents-ingress.service agents-cloudflared.service; do
    if systemctl is-active --quiet "$u"; then
      log "NOTE: $u is running with its old unit; restart it when convenient (agentsd: via deploy-prod.sh)"
    fi
  done
fi

# 8. Status of operator-provided files (contents are never printed).
log "status of operator-provided files"
missing=0
for f in /etc/agents/agents.toml /etc/agents/aws-credentials /etc/agents/cloudflared.token; do
  if [ -s "$f" ]; then log "ok: $f"; else log "MISSING: $f"; missing=1; fi
done
for k in AGENTS_MASTER_KEY AGENTS_LINK_SIGNING_KEY DISCORD_CLIENT_SECRET; do
  if grep -q "^$k=." /etc/agents/agents.env; then
    log "ok: $k in /etc/agents/agents.env"
  else
    log "MISSING: $k in /etc/agents/agents.env"; missing=1
  fi
done
if [ "$(stat -c '%a %U' /etc/agents/agents.env)" != "600 agents" ]; then
  log "WARNING: /etc/agents/agents.env should be 0600 owned by agents"
fi
for f in /etc/agents/r2.env /etc/agents/backup-age.pub; do
  if [ -s "$f" ]; then log "ok: $f"; else log "missing (off-site backup skipped until present): $f"; fi
done
if [ -s /etc/agents/r2.env ] && [ "$(stat -c '%a %U' /etc/agents/r2.env)" != "600 agents" ]; then
  log "WARNING: /etc/agents/r2.env should be 0600 owned by agents"
fi
if [ -L /usr/local/bin/agentsd ] && [ -x /usr/local/bin/agentsd ]; then
  log "ok: release $(cat /usr/local/bin/agentsd.sha 2>/dev/null || echo '?') installed"
else
  log "no release installed yet: install one with scripts/deploy-prod.sh (from your machine)"
fi
for u in agentsd.service agents-ingress.service agents-cloudflared.service; do
  log "$u: $(systemctl is-enabled "$u" 2>/dev/null || true), $(systemctl is-active "$u" 2>/dev/null || true)"
done
if ingress_external; then
  log "[ingress] mode = \"external\": the tunnel needs the path rule /webhooks/line -> http://localhost:8081 before the catch-all"
else
  log "[ingress] mode is embedded: agents-ingress stays unused"
fi

if [ "$CHANGES" = 0 ]; then
  log "done: no changes"
else
  log "done: $CHANGES change(s)"
fi
if [ "$missing" = 1 ]; then
  log "some operator-provided files are missing (see above)"
fi
