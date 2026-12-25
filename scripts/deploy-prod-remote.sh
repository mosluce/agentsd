#!/usr/bin/env bash
# Host-side steps of scripts/deploy-prod.sh (prod-to-vps design D3/D4).
# Not meant to be run by hand: deploy-prod.sh streams this file over SSH,
#   ssh <host> sudo -n bash -s -- <command> [args...] < deploy-prod-remote.sh
# and parses its `key=value` output. Runs as root on the host. Never prints
# secrets: preflight output is agentsd's own report (counts, no values).
#
# Layout:
#   /opt/agents/releases/<sha>/{agentsd,agentsd.sha256,SOURCE_SHA,tools-tree,
#                               tools-image,previous,db_version}
#     db_version: DB migration version when the release last started healthy
#   /opt/agents/current -> releases/<sha>
#   /usr/local/bin/agentsd -> /opt/agents/current/agentsd
#   /usr/local/bin/agentsd.sha                 current SHA
#   /opt/agents/started                        marker: agentsd has been
#                                              started on this host before
#   /var/backups/agents/pre-deploy-<sha>.{db,version}
#   /var/backups/agents/pre-restore-<UTC time>.db  live DB before a restore
set -euo pipefail

RELEASES=/opt/agents/releases
CURRENT=/opt/agents/current
STARTED=/opt/agents/started
BIN_LINK=/usr/local/bin/agentsd
SHA_FILE=/usr/local/bin/agentsd.sha
DATA=/var/lib/agents/data
DB="$DATA/agents.db"
BACKUPS=/var/backups/agents
PREFLIGHT=/var/lib/agents/preflight
CONFIG=/etc/agents/agents.toml
ENV_FILE=/etc/agents/agents.env
SERVE_UNIT=agents-preflight-serve
# Not 8081: that is the [ingress] listener of agents-ingress.
SERVE_ADDR=127.0.0.1:8082
KEEP=5

log() { printf '[host] %s\n' "$*" >&2; }
die() { printf '[host] ERROR: %s\n' "$*" >&2; exit 1; }

valid_sha() { [[ "${1:-}" =~ ^[0-9a-f]{40}$ ]] || die "invalid sha: ${1:-<empty>}"; }

current_sha() {
  local t
  t="$(readlink "$CURRENT" 2>/dev/null)" || return 0
  basename "$t"
}

db_version() {
  if [ -f "$DB" ]; then
    sqlite3 -readonly "$DB" 'SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations' 2>/dev/null || echo 0
  else
    echo 0
  fi
}

file_or_empty() { cat "$1" 2>/dev/null || true; }

dev_image_id() { docker image inspect -f '{{.Id}}' agents-tools:dev 2>/dev/null || true; }

# ingress_external: /etc/agents/agents.toml has [ingress] mode = "external",
# i.e. agents-ingress (not agentsd) owns the Discord gateways and the LINE
# webhook. In embedded mode a second receiver would double-connect.
ingress_external() {
  awk '
    /^[[:space:]]*\[/ { in_ingress = ($0 ~ /^[[:space:]]*\[ingress\][[:space:]]*(#.*)?$/) }
    in_ingress && /^[[:space:]]*mode[[:space:]]*=[[:space:]]*"external"/ { found = 1 }
    END { exit !found }' "$CONFIG" 2>/dev/null
}

http_code() { curl -s -o /dev/null -m 5 -w '%{http_code}' "$1" 2>/dev/null || true; }

# Remove preflight snapshots (tenant data) left behind by a preflight whose
# cleanup never ran (e.g. the SSH session and the EXIT trap both died). A
# preflight lasts at most RuntimeMaxSec (900 s), so one hour is safely stale.
stale_preflight_cleanup() {
  local d
  [ -d "$PREFLIGHT" ] || return 0
  while IFS= read -r d; do
    [ -n "$d" ] || continue
    rm -rf "$d"
    log "removed stale preflight snapshot $d"
  done < <(find "$PREFLIGHT" -mindepth 1 -maxdepth 1 -mmin +60 2>/dev/null)
}

# state [<sha>]: everything deploy-prod.sh needs to plan, as key=value.
# release_hash is the sha256 of releases/<sha>/agentsd (empty: not there);
# release_db_version is the DB version recorded when <sha> last started
# healthy (empty: unknown).
cmd_state() {
  local sha="${1:-}" cur hash=""
  [ -z "$sha" ] || valid_sha "$sha"
  stale_preflight_cleanup
  cur="$(current_sha)"
  if [ -n "$sha" ] && [ -f "$RELEASES/$sha/agentsd" ]; then
    hash="$(sha256sum "$RELEASES/$sha/agentsd" | cut -d' ' -f1)"
  fi
  echo "current=$cur"
  if [ -n "$cur" ]; then
    echo "previous=$(file_or_empty "$RELEASES/$cur/previous")"
    echo "current_predeploy_version=$(file_or_empty "$BACKUPS/pre-deploy-$cur.version")"
  fi
  echo "active=$(systemctl is-active agentsd 2>/dev/null || true)"
  echo "ingress=$(systemctl is-active agents-ingress 2>/dev/null || true)"
  if [ -e "$STARTED" ]; then echo "started_before=1"; else echo "started_before=0"; fi
  echo "release_hash=$hash"
  if [ -n "$sha" ]; then
    echo "release_image=$(docker image inspect -f '{{.Id}}' "agents-tools:${sha:0:12}" 2>/dev/null || true)"
    echo "release_db_version=$(file_or_empty "$RELEASES/$sha/db_version" | tr -d '[:space:]')"
  fi
  echo "recorded_tools_tree=$(file_or_empty /opt/agents/tools-tree)"
  echo "dev_image=$(dev_image_id)"
  echo "db_version=$(db_version)"
  if [ -f "$DB" ]; then echo "has_db=1"; else echo "has_db=0"; fi
}

# incoming-path <sha>: private staging dir for the upload.
cmd_incoming() {
  local sha="$1"
  valid_sha "$sha"
  rm -rf "$RELEASES/.incoming-$sha"
  install -d -m 0700 "$RELEASES/.incoming-$sha"
}

# install <sha> <expected sha256>: verify the uploaded files and move them to
# releases/<sha>. A mismatch removes the upload; nothing else changes.
cmd_install() {
  local sha="$1" want="$2" inc got
  valid_sha "$sha"
  inc="$RELEASES/.incoming-$sha"
  [ -f "$inc/agentsd" ] || die "upload missing: $inc/agentsd"
  got="$(sha256sum "$inc/agentsd" | cut -d' ' -f1)"
  if [ "$got" != "$want" ]; then
    rm -rf "$inc"
    die "sha256 mismatch on the host for agentsd (expected $want, got $got); upload discarded"
  fi
  (cd "$inc" && sha256sum --quiet -c agentsd.sha256) || { rm -rf "$inc"; die "agentsd.sha256 check failed on the host"; }
  [ "$(tr -d '[:space:]' < "$inc/SOURCE_SHA")" = "$sha" ] || { rm -rf "$inc"; die "SOURCE_SHA does not match $sha"; }
  chmod 0755 "$inc/agentsd"
  chmod 0644 "$inc/agentsd.sha256" "$inc/SOURCE_SHA" "$inc/tools-tree"
  chown -R root:root "$inc"
  chmod 0755 "$inc"
  if [ -d "$RELEASES/$sha" ]; then
    [ "$(current_sha)" != "$sha" ] || die "release $sha is current; refusing to replace it in place"
    rm -rf "${RELEASES:?}/$sha"
  fi
  mv "$inc" "$RELEASES/$sha"
  "$RELEASES/$sha/agentsd" --version >&2 || die "the new binary does not run on this host"
  log "release $sha installed and verified ($want)"
}

# tools-adopt <sha>: the tool image is unchanged; the release uses the
# image agents-tools:dev points at now.
cmd_tools_adopt() {
  local sha="$1" id
  valid_sha "$sha"
  id="$(dev_image_id)"
  [ -n "$id" ] || die "agents-tools:dev does not exist"
  echo "$id" > "$RELEASES/$sha/tools-image"
  log "tool image unchanged ($id)"
}

# tools-built <sha>: record agents-tools:<sha12> for the release and point
# agents-tools:dev at it.
cmd_tools_built() {
  local sha="$1" id
  valid_sha "$sha"
  id="$(docker image inspect -f '{{.Id}}' "agents-tools:${sha:0:12}")" || die "agents-tools:${sha:0:12} missing"
  echo "$id" > "$RELEASES/$sha/tools-image"
  cmd_tools_use "$sha"
}

# tools-use <sha>: point agents-tools:dev at the release's tool image.
cmd_tools_use() {
  local sha="$1" id
  valid_sha "$sha"
  id="$(file_or_empty "$RELEASES/$sha/tools-image")"
  if [ -z "$id" ] || ! docker image inspect "$id" >/dev/null 2>&1; then
    log "WARNING: no recorded tool image for $sha; agents-tools:dev left as is"
    return 0
  fi
  docker tag "$id" agents-tools:dev
  cp "$RELEASES/$sha/tools-tree" /opt/agents/tools-tree
  log "agents-tools:dev -> $id (release ${sha:0:12})"
}

# tools-restore <image id> <tools tree>: undo a dev re-tag before the switch.
cmd_tools_restore() {
  local id="$1" tree="$2"
  [ -n "$id" ] || return 0
  docker tag "$id" agents-tools:dev
  if [ -n "$tree" ]; then echo "$tree" > /opt/agents/tools-tree; fi
  log "agents-tools:dev restored to $id"
}

preflight_cleanup() {
  local sha="$1"
  systemctl stop "$SERVE_UNIT" >/dev/null 2>&1 || true
  systemctl reset-failed "$SERVE_UNIT" >/dev/null 2>&1 || true
  rm -rf "${PREFLIGHT:?}/$sha"
}

cmd_preflight_cleanup() { valid_sha "$1"; preflight_cleanup "$1"; }

# preflight <sha>: run the new binary's preflight on a snapshot of the DB,
# then serve the console from the snapshot on 127.0.0.1:8082 and expect 200.
# The snapshot (tenant data) is always deleted.
cmd_preflight() {
  local sha="$1" bin snap code=""
  valid_sha "$sha"
  bin="$RELEASES/$sha/agentsd"
  [ -x "$bin" ] || die "release $sha is not installed"
  snap="$PREFLIGHT/$sha"
  # shellcheck disable=SC2064
  trap "preflight_cleanup '$sha'" EXIT
  trap 'exit 129' HUP INT TERM PIPE
  preflight_cleanup "$sha"
  # Releases older than this subcommand (prod-to-vps) cannot be
  # preflighted, so deploy-prod.sh cannot install them.
  if ! "$bin" preflight --help >/dev/null 2>&1; then
    die "release $sha predates \`agentsd preflight\`; deploy a newer main commit"
  fi
  install -d -m 0700 -o agents -g agents "$PREFLIGHT" "$snap"
  if [ -f "$DB" ]; then
    runuser -u agents -- sqlite3 "$DB" ".backup '$snap/agents.db'"
    log "DB snapshot taken for preflight (version $(db_version))"
  else
    log "no production DB yet: preflight runs on an empty data dir"
  fi

  local props=(--uid=agents --gid=agents -p SupplementaryGroups=docker
    -p "EnvironmentFile=$ENV_FILE" -p WorkingDirectory=/var/lib/agents -p UMask=0077)
  log "preflight: agentsd preflight --data-dir $snap"
  if ! systemd-run --quiet --collect --wait --pipe "${props[@]}" -p RuntimeMaxSec=900 \
    "$bin" --config "$CONFIG" preflight --data-dir "$snap" </dev/null; then
    die "preflight failed"
  fi

  log "preflight: serving the console on $SERVE_ADDR"
  systemd-run --quiet --collect --unit="$SERVE_UNIT" "${props[@]}" -p RuntimeMaxSec=300 \
    "$bin" --config "$CONFIG" preflight --data-dir "$snap" --serve "$SERVE_ADDR" </dev/null >/dev/null
  local i
  for i in $(seq 1 30); do
    code="$(http_code "http://$SERVE_ADDR/console/login")"
    [ "$code" = 200 ] && break
    if ! systemctl is-active --quiet "$SERVE_UNIT"; then break; fi
    sleep 2
  done
  if [ "$code" != 200 ]; then
    journalctl -u "$SERVE_UNIT" --no-pager -n 40 -o cat >&2 || true
    die "preflight --serve: /console returned '${code:-no response}' (after ${i}x2 s)"
  fi
  log "preflight passed: /console/login 200 from the snapshot"
}

# backup <sha>: pre-deploy DB backup; prints the migration version.
cmd_backup() {
  local sha="$1" v
  valid_sha "$sha"
  v="$(db_version)"
  if [ -f "$DB" ]; then
    runuser -u agents -- sqlite3 "$DB" ".backup '$BACKUPS/pre-deploy-$sha.db'"
    echo "$v" > "$BACKUPS/pre-deploy-$sha.version"
    chown agents:agents "$BACKUPS/pre-deploy-$sha.version"
    log "pre-deploy backup $BACKUPS/pre-deploy-$sha.db (migration version $v)"
  else
    log "no DB: no pre-deploy backup"
  fi
  echo "db_version=$v"
}

cmd_db_version() { echo "db_version=$(db_version)"; }

# restore-db <sha>: restore pre-deploy-<sha>.db (agentsd must be stopped).
# agents-ingress is stopped first: it writes inbound events to the DB, and
# replacing the file under it would send those writes to the unlinked old
# file. `start` (or `ingress`) brings it back. Events received since the
# backup are discarded with the rest of the DB.
# The live DB is first copied to pre-restore-<UTC time>.db, so a mistaken
# restore can be undone; the newest $KEEP of those are kept.
cmd_restore_db() {
  local sha="$1" src keep f
  valid_sha "$sha"
  src="$BACKUPS/pre-deploy-$sha.db"
  [ -f "$src" ] || die "no backup $src"
  ! systemctl is-active --quiet agentsd || die "agentsd is running; stop it before restoring"
  if systemctl is-active --quiet agents-ingress; then
    systemctl stop agents-ingress
    log "agents-ingress stopped for the restore"
  fi
  if [ -f "$DB" ]; then
    keep="$BACKUPS/pre-restore-$(date -u +%Y%m%dT%H%M%SZ).db"
    runuser -u agents -- sqlite3 "$DB" ".backup '$keep'" \
      || die "could not copy the live DB to $keep; nothing restored"
    log "live DB (version $(db_version)) kept as $keep"
    # shellcheck disable=SC2012
    for f in $(ls -1t "$BACKUPS"/pre-restore-*.db 2>/dev/null | tail -n +$((KEEP + 1))); do
      rm -f "$f"
      log "pruned $(basename "$f")"
    done
  fi
  install -m 0600 -o agents -g agents "$src" "$DB.restore"
  rm -f "$DB-wal" "$DB-shm"
  mv "$DB.restore" "$DB"
  log "database restored from $src (version $(db_version))"
}

# run_timeout_secs from [limits] (default 600).
read_run_timeout() {
  local v
  v="$(awk '
    /^[[:space:]]*\[/ { in_limits = ($0 ~ /^[[:space:]]*\[limits\][[:space:]]*(#.*)?$/); next }
    in_limits && /^[[:space:]]*run_timeout_secs[[:space:]]*=/ {
      sub(/^[^=]*=[[:space:]]*/, ""); sub(/[[:space:]]*(#.*)?$/, ""); print; exit
    }' "$CONFIG" 2>/dev/null || true)"
  if [[ "$v" =~ ^[0-9]+$ ]]; then echo "$v"; else echo 600; fi
}

# wait-idle <max seconds>: poll the DB every 5 s until the worker has no
# running run and no claimed inbound event (prod-deployment "等 worker 閒置才
# 重啟"; same query as scripts/prod-deploy.sh). Runs started more than
# run_timeout + 60 s ago cannot still be running (crash leftovers) and are
# ignored. Prints idle=1, or exits 3 after <max seconds> without changing
# anything. Returns at once when agentsd is not running.
cmd_wait_idle() {
  local max="$1" run_timeout window deadline out live stale claimed last="" noted=""
  [[ "$max" =~ ^[0-9]+$ ]] || die "wait-idle needs a number of seconds"
  if ! systemctl is-active --quiet agentsd || [ ! -f "$DB" ]; then
    log "agentsd is not running: nothing to wait for"
    echo "idle=1"
    return 0
  fi
  run_timeout="$(read_run_timeout)"
  window=$((run_timeout + 60))
  deadline=$((SECONDS + max))
  log "waiting for an idle worker (run_timeout_secs=$run_timeout, max wait ${max}s)"
  # started_at is RFC3339 UTC ('...+00:00'), so a text comparison works.
  local cutoff="strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now', '-$window seconds')"
  local q="SELECT
    (SELECT count(*) FROM runs WHERE result = 'running' AND started_at >= $cutoff),
    (SELECT count(*) FROM runs WHERE result = 'running' AND started_at < $cutoff),
    (SELECT count(*) FROM inbound_events WHERE state = 'claimed');"
  while :; do
    if out="$(runuser -u agents -- sqlite3 -cmd '.timeout 5000' "$DB" "$q" 2>&1)"; then
      IFS='|' read -r live stale claimed <<<"$out"
      if [[ "$live$stale$claimed" =~ ^[0-9]+$ ]]; then
        if [ "$stale" -gt 0 ] && [ -z "$noted" ]; then
          log "ignoring $stale stale 'running' row(s) started more than ${window}s ago"
          noted=1
        fi
        if [ "$live" -eq 0 ] && [ "$claimed" -eq 0 ]; then
          log "worker is idle"
          echo "idle=1"
          return 0
        fi
        if [ "$live|$claimed" != "$last" ]; then
          log "busy: $live running run(s), $claimed claimed inbound event(s)"
          last="$live|$claimed"
        fi
      else
        log "WARNING: unexpected idle query output: $out"
      fi
    else
      log "WARNING: idle query failed: $out"
    fi
    if [ "$SECONDS" -ge "$deadline" ]; then
      log "worker not idle after ${max}s"
      exit 3
    fi
    sleep 5
  done
}

cmd_stop() {
  if systemctl is-active --quiet agentsd; then
    log "stopping agentsd (drains running runs, up to TimeoutStopSec)"
    local t=$SECONDS
    systemctl stop agentsd
    log "agentsd stopped after $((SECONDS - t)) s"
  else
    log "agentsd is not running"
  fi
}

# switch <sha>: point current (and /usr/local/bin/agentsd) at the release.
cmd_switch() {
  local sha="$1" cur
  valid_sha "$sha"
  [ -x "$RELEASES/$sha/agentsd" ] || die "release $sha is not installed"
  cur="$(current_sha)"
  if [ -n "$cur" ] && [ "$cur" != "$sha" ] && [ "${2:-}" = --record-previous ]; then
    echo "$cur" > "$RELEASES/$sha/previous"
  fi
  ln -sfn "releases/$sha" "$CURRENT.new"
  mv -T "$CURRENT.new" "$CURRENT"
  if [ "$(readlink "$BIN_LINK" 2>/dev/null || true)" != "$CURRENT/agentsd" ]; then
    ln -sfn "$CURRENT/agentsd" "$BIN_LINK.new"
    mv -T "$BIN_LINK.new" "$BIN_LINK"
  fi
  touch "$RELEASES/$sha"
  log "current -> releases/$sha"
}

# start [--first]: start agentsd, then agents-ingress if it is not running
# (external mode only; it waits for agentsd's migrations itself); prints the
# NRestarts baseline. A running ingress is left alone: `ingress restart`
# moves it to a new release. --first also starts agents-cloudflared (a
# no-op when it already runs: the new host has its own tunnel and domain,
# design D7) and enables nothing: `record --started --enable` does that once
# the health check passed, and `first-abort` undoes a failed first start.
cmd_start() {
  if [ "${1:-}" = --first ]; then
    systemctl start agentsd
    systemctl start agents-cloudflared
    log "agentsd started, agents-cloudflared running (first start on this host)"
  else
    systemctl start agentsd
    log "agentsd started"
  fi
  ingress_ensure
  echo "nrestarts=$(systemctl show -p NRestarts --value agentsd)"
}

ingress_ensure() {
  if ! ingress_external; then
    if systemctl is-active --quiet agents-ingress; then
      systemctl stop agents-ingress
      log "agents-ingress stopped: [ingress] mode is not \"external\""
    fi
  elif ! systemctl is-active --quiet agents-ingress; then
    systemctl start agents-ingress
    log "agents-ingress started"
  fi
}

# ingress restart: run agents-ingress on the current release (external mode
# only; stops it otherwise). Prints ingress=<state> after a few seconds.
cmd_ingress() {
  [ "${1:-}" = restart ] || die "usage: ingress restart"
  if ingress_external; then
    systemctl restart agents-ingress
    log "agents-ingress restarted on $(current_sha | cut -c1-12)"
    sleep 5
  else
    ingress_ensure
  fi
  echo "ingress=$(systemctl is-active agents-ingress 2>/dev/null || true)"
}

cmd_health() {
  echo "active=$(systemctl is-active agentsd 2>/dev/null || true)"
  echo "nrestarts=$(systemctl show -p NRestarts --value agentsd)"
  echo "http=$(http_code http://127.0.0.1:8080/console/login)"
  echo "ingress=$(systemctl is-active agents-ingress 2>/dev/null || true)"
}

cmd_journal() { journalctl -u "${2:-agentsd}" --no-pager -n "${1:-30}" -o cat >&2 || true; }

# record <sha> [--started [--enable]]: agentsd.sha; with --started also the
# started marker and the release's DB version (what --rollback compares);
# --enable enables agentsd and agents-cloudflared (after a first start), and
# agents-ingress in external mode.
cmd_record() {
  local sha="$1" v
  valid_sha "$sha"
  echo "$sha" > "$SHA_FILE"
  chmod 0644 "$SHA_FILE"
  if [ "${2:-}" = --started ]; then
    touch "$STARTED"
    v="$(db_version)"
    echo "$v" > "$RELEASES/$sha/db_version"
    chmod 0644 "$RELEASES/$sha/db_version"
    log "release ${sha:0:12} runs DB version $v"
    if [ "${3:-}" = --enable ]; then
      systemctl enable agentsd agents-cloudflared >/dev/null 2>&1
      log "agentsd and agents-cloudflared enabled"
      if ingress_external; then
        systemctl enable agents-ingress >/dev/null 2>&1
        log "agents-ingress enabled"
      fi
    fi
  fi
  log "recorded $SHA_FILE = $sha"
}

# first-abort: undo a failed first start: stop and disable agentsd and
# agents-ingress (same bot tokens as the old host) and drop the started
# marker so --first-start can be run again. cloudflared stays up: it only
# serves this host's own tunnel and domain.
cmd_first_abort() {
  systemctl disable --now agents-ingress agentsd >/dev/null 2>&1 || true
  rm -f "$STARTED"
  log "agentsd and agents-ingress stopped and disabled (cloudflared: $(systemctl is-active agents-cloudflared 2>/dev/null || true))"
}

# prune: keep the current release, its recorded previous one (the default
# --rollback target) and the newest $KEEP others; $KEEP pre-deploy backups;
# drop tool image tags no kept release uses.
cmd_prune() {
  local cur prev="" d s keep_ids id n=0
  cur="$(current_sha)"
  [ -z "$cur" ] || prev="$(file_or_empty "$RELEASES/$cur/previous" | tr -d '[:space:]')"
  # shellcheck disable=SC2045  # release dirs are 40-hex names
  for d in $(ls -1dt "$RELEASES"/*/ 2>/dev/null); do
    s="$(basename "$d")"
    [[ "$s" =~ ^[0-9a-f]{40}$ ]] || continue
    if [ "$s" = "$cur" ] || [ "$s" = "$prev" ]; then continue; fi
    n=$((n + 1))
    if [ "$n" -gt "$KEEP" ]; then
      rm -rf "${RELEASES:?}/$s"
      log "pruned release $s"
    fi
  done
  keep_ids="$(cat "$RELEASES"/*/tools-image 2>/dev/null || true)"
  for t in $(docker image ls agents-tools --format '{{.Tag}}' 2>/dev/null); do
    [[ "$t" =~ ^[0-9a-f]{12}$ ]] || continue
    id="$(docker image inspect -f '{{.Id}}' "agents-tools:$t" 2>/dev/null || true)"
    if [ -n "$id" ] && ! grep -qxF "$id" <<<"$keep_ids"; then
      # Removes the tag; the image goes only when no other tag (dev) uses it.
      if docker rmi "agents-tools:$t" >/dev/null 2>&1; then log "removed tag agents-tools:$t"; fi
    fi
  done
  # shellcheck disable=SC2012
  for f in $(ls -1t "$BACKUPS"/pre-deploy-*.db 2>/dev/null | tail -n +$((KEEP + 1))); do
    rm -f "$f" "${f%.db}.version"
    log "pruned $(basename "$f")"
  done
}

cmd_status() {
  local cur d s mark
  cur="$(current_sha)"
  echo "host:         $(hostname)"
  echo "current:      ${cur:-<none>}"
  echo "agentsd.sha:  $(file_or_empty "$SHA_FILE" | tr -d '\n')"
  echo "agentsd:      $(systemctl is-active agentsd 2>/dev/null || true) (NRestarts=$(systemctl show -p NRestarts --value agentsd 2>/dev/null))"
  echo "ingress:      $(systemctl is-active agents-ingress 2>/dev/null || true) ($(ingress_external && echo 'external mode' || echo 'not external: unused'))"
  echo "cloudflared:  $(systemctl is-active agents-cloudflared 2>/dev/null || true)"
  echo "tool image:   agents-tools:dev = $(dev_image_id)"
  echo "db version:   $(db_version)"
  echo "releases (newest first):"
  # shellcheck disable=SC2045  # release dirs are 40-hex names
  for d in $(ls -1dt "$RELEASES"/*/ 2>/dev/null); do
    s="$(basename "$d")"
    [[ "$s" =~ ^[0-9a-f]{40}$ ]] || continue
    mark=" "; [ "$s" = "$cur" ] && mark="*"
    echo "  $mark $s  installed $(date -u -r "$d" +%Y-%m-%dT%H:%MZ)  previous=$(file_or_empty "$d/previous" | cut -c1-12)  db_version=$(file_or_empty "$d/db_version" | tr -d '[:space:]')"
  done
  echo "pre-deploy backups:"
  # shellcheck disable=SC2012
  ls -1t "$BACKUPS"/pre-deploy-*.db 2>/dev/null | while read -r f; do
    echo "    $(basename "$f")  version=$(file_or_empty "${f%.db}.version")"
  done
  # shellcheck disable=SC2012
  ls -1t "$BACKUPS"/pre-restore-*.db 2>/dev/null | while read -r f; do
    echo "    $(basename "$f")  (live DB before a restore)"
  done
}

cmd="${1:-}"
shift || true
case "$cmd" in
  state) cmd_state "$@" ;;
  incoming) cmd_incoming "$@" ;;
  install) cmd_install "$@" ;;
  tools-adopt) cmd_tools_adopt "$@" ;;
  tools-built) cmd_tools_built "$@" ;;
  tools-use) cmd_tools_use "$@" ;;
  tools-restore) cmd_tools_restore "$@" ;;
  preflight) cmd_preflight "$@" ;;
  preflight-cleanup) cmd_preflight_cleanup "$@" ;;
  backup) cmd_backup "$@" ;;
  db-version) cmd_db_version ;;
  restore-db) cmd_restore_db "$@" ;;
  wait-idle) cmd_wait_idle "$@" ;;
  stop) cmd_stop ;;
  switch) cmd_switch "$@" ;;
  start) cmd_start "$@" ;;
  ingress) cmd_ingress "$@" ;;
  health) cmd_health ;;
  journal) cmd_journal "$@" ;;
  record) cmd_record "$@" ;;
  first-abort) cmd_first_abort ;;
  prune) cmd_prune ;;
  status) cmd_status ;;
  *) die "unknown command: ${cmd:-<none>}" ;;
esac
