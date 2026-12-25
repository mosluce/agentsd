#!/usr/bin/env bash
# Deploy a commit from origin/main to prod (Lima VM `agents-prod`).
#
# Run on the Mac:
#   scripts/prod-deploy.sh <main-sha> [--with-ingress] [--stage-only] [--max-wait <minutes>]
#
# Host side (this machine):
#   1. git fetch origin; refuse unless <sha> is an ancestor of origin/main
#   2. git archive <sha> -> <toplevel>/target/deploy-src-<short>/ (reused when
#      its DEPLOY_SHA marker matches)
#   3. run the steps below inside the VM, using the copy of THIS script from
#      the exported tree, so the deploy logic always matches the code deployed
#
# VM side (`--vm <step>`, invoked by the host through vm_run):
#   stage            cargo deny + release build -> agentsd.next + agentsd.next.sha
#                    (skipped when agentsd.next.sha already equals the sha)
#   wait-idle        poll the DB until no live run and no claimed inbound event
#   current-sha      print the sha recorded in agentsd.sha
#   swap             back up DB + binary, swap in agentsd.next, restart agentsd,
#                    verify start; on failure restore binary AND DB, restart old
#   restart-ingress  restart agents-ingress and verify it reconnects
#   report           print deployed sha, sha256, backups, rollback commands
#
# VM-side paths and timings can be overridden by environment variables (used
# by scripts/tests/prod-deploy.test.sh); defaults are the prod values.
#
# Exit codes: 0 ok, 1 unexpected error, 2 bad arguments / commit not on
# origin/main, 3 wait-for-idle timed out (prod unchanged), 4 new version failed
# to start and was rolled back, 5 ingress restart failed (worker kept the new
# version), 6 audit/build failed (prod unchanged), 7 rollback failed.
set -euo pipefail

EXIT_USAGE=2
EXIT_IDLE_TIMEOUT=3
EXIT_ROLLED_BACK=4
EXIT_INGRESS=5
EXIT_STAGE=6
EXIT_ROLLBACK_FAILED=7

usage() {
  cat <<'EOF'
Usage: scripts/prod-deploy.sh <main-sha> [options]

Deploy a commit that is on origin/main to prod (Lima VM agents-prod).

Options:
  --with-ingress       also restart agents-ingress, after agentsd started OK
                       (needed when ingress code, [ingress]/[line]/[shared_bot]
                       config or ingress secrets changed)
  --stage-only         only audit + build + stage agentsd.next; restart nothing
  --max-wait <minutes> how long to wait for the worker to become idle
                       (default 15; 0 = check once)
  -h, --help           show this help

Environment (host): LIMACTL (default ~/.local/lima/bin/limactl),
                    VM (default agents-prod)

Exit codes:
  0 deployed (or staged with --stage-only)
  1 unexpected error
  2 bad arguments, or the commit is not on origin/main
  3 worker did not become idle within --max-wait; prod unchanged
  4 new version failed to start; binary and DB were rolled back
  5 agents-ingress failed to restart; agentsd keeps the new version
  6 supply-chain audit or build failed; prod unchanged
  7 new version failed AND the rollback did not come back up
EOF
}

log() { printf '[prod-deploy] %s\n' "$*"; }
warn() { printf '[prod-deploy] WARNING: %s\n' "$*" >&2; }
die() {
  local code=$1
  shift
  printf '[prod-deploy] ERROR: %s\n' "$*" >&2
  exit "$code"
}

is_uint() {
  case "${1:-}" in
    '' | *[!0-9]*) return 1 ;;
    *) return 0 ;;
  esac
}

# ---------------------------------------------------------------------------
# VM side
# ---------------------------------------------------------------------------

vm_init() {
  BIN_DIR=${BIN_DIR:-/usr/local/bin}
  DB=${DB:-/var/lib/agents/data/agents.db}
  BACKUP_DIR=${BACKUP_DIR:-/var/backups/agents}
  CFG=${CFG:-/etc/agents/agents.toml}
  BUILD_TARGET=${BUILD_TARGET:-$HOME/target-prod-main}
  DB_USER=${DB_USER:-agents}
  IDLE_POLL_SECS=${IDLE_POLL_SECS:-5}
  START_TIMEOUT_SECS=${START_TIMEOUT_SECS:-60}
  START_POLL_SECS=${START_POLL_SECS:-2}
  WORKER_UNIT=${WORKER_UNIT:-agentsd}
  INGRESS_UNIT=${INGRESS_UNIT:-agents-ingress}
  export PATH="$HOME/.cargo/bin:$PATH"
}

sha256_of() {
  local out
  if command -v sha256sum >/dev/null 2>&1; then
    out=$(sudo sha256sum "$1")
  else
    out=$(sudo shasum -a 256 "$1")
  fi
  printf '%s\n' "${out%% *}"
}

# Wait until <unit> is active and its journal since <since> contains every
# given pattern. The journal is read into a variable first: piping journalctl
# into `grep -q` under pipefail fails with SIGPIPE even when the line exists.
wait_for_unit() {
  local unit=$1 since=$2
  shift 2
  local deadline=$((SECONDS + START_TIMEOUT_SECS)) state journal p missing
  while :; do
    state=$(systemctl is-active "$unit" 2>/dev/null || true)
    journal=$(sudo journalctl -u "$unit" --since "$since" --no-pager -o cat 2>/dev/null || true)
    missing=""
    for p in "$@"; do
      case "$journal" in
        *"$p"*) ;;
        *)
          missing=$p
          break
          ;;
      esac
    done
    if [ "$state" = "active" ] && [ -z "$missing" ]; then
      return 0
    fi
    if [ "$SECONDS" -ge "$deadline" ]; then
      warn "$unit not ready after ${START_TIMEOUT_SECS}s (is-active: ${state:-unknown}; missing log line: '${missing}')"
      if [ -n "$journal" ]; then
        warn "last journal lines of $unit since $since:"
        tail -n 20 <<<"$journal" >&2
      fi
      return 1
    fi
    sleep "$START_POLL_SECS"
  done
}

vm_stage() {
  local sha=$1
  local src next="$BIN_DIR/agentsd.next" nextsha="$BIN_DIR/agentsd.next.sha" marker
  src=$(cd "$(dirname "$0")/.." && pwd)

  if [ -f "$next" ] && [ -f "$nextsha" ] && [ "$(cat "$nextsha")" = "$sha" ]; then
    log "agentsd.next is already staged for $sha; skipping audit and build"
    return 0
  fi

  marker=$(cat "$src/DEPLOY_SHA" 2>/dev/null || true)
  case "$marker" in
    "$sha"*) ;;
    *) die 1 "source tree $src is not an export of $sha (DEPLOY_SHA='$marker')" ;;
  esac

  cd "$src"
  log "supply-chain audit (cargo deny) in $src"
  if ! cargo deny check advisories sources bans licenses; then
    die "$EXIT_STAGE" "cargo deny failed; nothing was installed, prod unchanged"
  fi
  log "release build (CARGO_TARGET_DIR=$BUILD_TARGET)"
  if ! CARGO_TARGET_DIR="$BUILD_TARGET" cargo build --release --locked -q -p agentsd; then
    die "$EXIT_STAGE" "cargo build failed; nothing was installed, prod unchanged"
  fi

  # Drop the old marker first so a half-finished install never looks staged.
  sudo rm -f "$nextsha"
  sudo install -m 0755 "$BUILD_TARGET/release/agentsd" "$next"
  printf '%s\n' "$sha" | sudo tee "$nextsha" >/dev/null
  log "staged $next ($sha, sha256 $(sha256_of "$next"))"
}

read_run_timeout() {
  local v
  v=$(sudo awk '
    /^[[:space:]]*\[/ { in_limits = ($0 ~ /^[[:space:]]*\[limits\][[:space:]]*(#.*)?$/); next }
    in_limits && /^[[:space:]]*run_timeout_secs[[:space:]]*=/ {
      sub(/^[^=]*=[[:space:]]*/, ""); sub(/[[:space:]]*(#.*)?$/, ""); print; exit
    }' "$CFG" 2>/dev/null || true)
  if is_uint "$v"; then
    printf '%s\n' "$v"
  else
    printf '600\n'
  fi
}

vm_wait_idle() {
  local max_wait=$1
  local run_timeout window deadline out live stale claimed last="" stale_noted=""
  run_timeout=$(read_run_timeout)
  window=$((run_timeout + 60))
  deadline=$((SECONDS + max_wait))
  log "waiting for an idle worker (run_timeout_secs=$run_timeout, max wait ${max_wait}s)"
  # Runs started before now - (run_timeout + 60s) cannot still be running: the
  # worker closes leftovers at startup, so such rows only exist after a crash.
  # started_at is RFC3339 UTC ('...+00:00'), so a text comparison works.
  local cutoff="strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now', '-$window seconds')"
  local q="SELECT
    (SELECT count(*) FROM runs WHERE result = 'running' AND started_at >= $cutoff),
    (SELECT count(*) FROM runs WHERE result = 'running' AND started_at < $cutoff),
    (SELECT count(*) FROM inbound_events WHERE state = 'claimed');"
  while :; do
    if out=$(sudo -u "$DB_USER" sqlite3 -cmd '.timeout 5000' "$DB" "$q" 2>&1); then
      IFS='|' read -r live stale claimed <<<"$out"
      if ! is_uint "$live" || ! is_uint "$stale" || ! is_uint "$claimed"; then
        warn "unexpected query output: $out"
      else
        if [ "$stale" -gt 0 ] && [ -z "$stale_noted" ]; then
          log "ignoring $stale stale 'running' row(s) started more than ${window}s ago"
          stale_noted=1
        fi
        if [ "$live" -eq 0 ] && [ "$claimed" -eq 0 ]; then
          log "worker is idle"
          return 0
        fi
        if [ "$live|$claimed" != "$last" ]; then
          log "busy: $live running run(s), $claimed claimed inbound event(s)"
          last="$live|$claimed"
        fi
      fi
    else
      warn "idle query failed: $out"
    fi
    if [ "$SECONDS" -ge "$deadline" ]; then
      die "$EXIT_IDLE_TIMEOUT" "worker not idle after ${max_wait}s; nothing was changed (agentsd.next stays staged)"
    fi
    sleep "$IDLE_POLL_SECS"
  done
}

vm_current_sha() {
  cat "$BIN_DIR/agentsd.sha" 2>/dev/null || printf 'unknown\n'
}

vm_swap() {
  local new=$1
  local bin="$BIN_DIR/agentsd" next="$BIN_DIR/agentsd.next" nextsha="$BIN_DIR/agentsd.next.sha"
  local old staged dbbak prevbin since

  [ -f "$next" ] && [ -f "$nextsha" ] || die 1 "nothing staged ($next / $nextsha missing)"
  staged=$(cat "$nextsha")
  [ "$staged" = "$new" ] || die 1 "staged agentsd.next is $staged, expected $new"
  [ -f "$bin" ] || die 1 "$bin does not exist"
  old=$(vm_current_sha)
  dbbak="$BACKUP_DIR/pre-deploy-$new.db"
  prevbin="$BIN_DIR/agentsd.prev-$old"

  log "backing up DB -> $dbbak"
  if ! sudo -u "$DB_USER" sqlite3 -cmd '.timeout 10000' "$DB" ".backup '$dbbak'"; then
    die 1 "DB backup failed; nothing was changed"
  fi
  log "backing up binary -> $prevbin"
  sudo cp -p "$bin" "$prevbin"
  if [ -f "$bin.sha" ]; then
    sudo cp -p "$bin.sha" "$prevbin.sha"
  fi

  sudo mv -f "$next" "$bin"
  sudo mv -f "$nextsha" "$bin.sha"
  since=$(date '+%Y-%m-%d %H:%M:%S')
  log "restarting $WORKER_UNIT ($old -> $new)"
  if sudo systemctl restart "$WORKER_UNIT" && wait_for_unit "$WORKER_UNIT" "$since" "agentsd is running"; then
    log "$WORKER_UNIT is running $new"
    return 0
  fi

  warn "ROLLING BACK: $new did not start; restoring binary $old and DB $dbbak"
  # Keep going on individual errors so as much as possible is restored.
  local restored=1
  sudo systemctl stop "$WORKER_UNIT" || restored=""
  sudo -u "$DB_USER" rm -f "$DB-wal" "$DB-shm" || restored=""
  sudo -u "$DB_USER" cp "$dbbak" "$DB" || restored=""
  sudo cp -p "$prevbin" "$bin" || restored=""
  if [ -f "$prevbin.sha" ]; then
    sudo cp -p "$prevbin.sha" "$bin.sha" || restored=""
  else
    sudo rm -f "$bin.sha" || true
  fi
  since=$(date '+%Y-%m-%d %H:%M:%S')
  sudo systemctl start "$WORKER_UNIT" || true
  if [ -n "$restored" ] && wait_for_unit "$WORKER_UNIT" "$since" "agentsd is running"; then
    printf 'ROLLED_BACK: %s failed to start; %s restored (binary + DB)\n' "$new" "$old" >&2
    exit "$EXIT_ROLLED_BACK"
  fi
  die "$EXIT_ROLLBACK_FAILED" "ROLLBACK FAILED: $old did not come back up either; check 'journalctl -u $WORKER_UNIT' now"
}

vm_restart_ingress() {
  local before since
  local want=("ingress is running")
  # Only require the shared bot line when the running ingress logged it.
  before=$(sudo journalctl -u "$INGRESS_UNIT" -n 2000 --no-pager -o cat 2>/dev/null || true)
  case "$before" in
    *"shared bot connected"*) want=("ingress is running" "shared bot connected") ;;
  esac
  since=$(date '+%Y-%m-%d %H:%M:%S')
  log "restarting $INGRESS_UNIT"
  if sudo systemctl restart "$INGRESS_UNIT" && wait_for_unit "$INGRESS_UNIT" "$since" "${want[@]}"; then
    log "$INGRESS_UNIT is running"
    return 0
  fi
  die "$EXIT_INGRESS" "$INGRESS_UNIT did not come back cleanly; the worker was NOT rolled back (systemd keeps restarting the ingress; check 'journalctl -u $INGRESS_UNIT')"
}

vm_report() {
  local new=$1 old=$2
  local bin="$BIN_DIR/agentsd" dbbak="$BACKUP_DIR/pre-deploy-$new.db" prevbin="$BIN_DIR/agentsd.prev-$old"
  local files count total
  printf '\n=== deploy summary ===\n'
  printf 'deployed sha:   %s\n' "$(vm_current_sha)"
  printf 'binary sha256:  %s\n' "$(sha256_of "$bin")"
  printf 'previous sha:   %s\n' "$old"
  printf 'DB backup:      %s\n' "$dbbak"
  printf 'binary backup:  %s (+ .sha)\n' "$prevbin"
  printf '\nrollback (inside the VM: limactl shell agents-prod):\n'
  printf '  sudo systemctl stop %s\n' "$WORKER_UNIT"
  printf '  sudo cp -p %s %s\n' "$prevbin" "$bin"
  printf '  sudo cp -p %s.sha %s.sha\n' "$prevbin" "$bin"
  printf '  # DB restore loses writes made since the deploy; needed when the new version ran a migration\n'
  printf '  sudo -u %s rm -f %s-wal %s-shm\n' "$DB_USER" "$DB" "$DB"
  printf '  sudo -u %s cp %s %s\n' "$DB_USER" "$dbbak" "$DB"
  printf '  sudo systemctl start %s\n' "$WORKER_UNIT"

  files=$(sudo find "$BACKUP_DIR" -maxdepth 1 -type f -name 'pre-deploy-*.db' 2>/dev/null || true)
  if [ -n "$files" ]; then
    count=$(printf '%s\n' "$files" | wc -l | tr -d ' ')
    # shellcheck disable=SC2086 # backup names never contain whitespace
    total=$(sudo du -ch $files | awk 'END { print $1 }')
    printf '\npre-deploy DB backups in %s: %s file(s), %s total (clean up manually)\n' "$BACKUP_DIR" "$count" "$total"
  fi
}

vm_main() {
  local step=${1:-}
  shift || true
  local sha="" old="unknown" max_wait=""
  while [ $# -gt 0 ]; do
    case "$1" in
      --sha) sha=${2:-}; shift 2 ;;
      --old) old=${2:-}; shift 2 ;;
      --max-wait-secs) max_wait=${2:-}; shift 2 ;;
      *) die "$EXIT_USAGE" "unknown VM argument: $1" ;;
    esac
  done
  vm_init
  case "$step" in
    stage)
      [ -n "$sha" ] || die "$EXIT_USAGE" "stage needs --sha"
      vm_stage "$sha"
      ;;
    wait-idle)
      is_uint "$max_wait" || die "$EXIT_USAGE" "wait-idle needs --max-wait-secs <n>"
      vm_wait_idle "$max_wait"
      ;;
    current-sha) vm_current_sha ;;
    swap)
      [ -n "$sha" ] || die "$EXIT_USAGE" "swap needs --sha"
      vm_swap "$sha"
      ;;
    restart-ingress) vm_restart_ingress ;;
    report)
      [ -n "$sha" ] || die "$EXIT_USAGE" "report needs --sha"
      vm_report "$sha" "$old"
      ;;
    *) die "$EXIT_USAGE" "unknown VM step: '$step'" ;;
  esac
}

# ---------------------------------------------------------------------------
# Host side
# ---------------------------------------------------------------------------

REMOTE_SCRIPT=""

# The single place that knows how to run a command inside prod. Moving prod off
# Lima means replacing this with ssh.
vm_run() {
  "${LIMACTL:-$HOME/.local/lima/bin/limactl}" shell "${VM:-agents-prod}" -- bash "$REMOTE_SCRIPT" --vm "$@"
}

host_main() {
  local sha="" with_ingress="" stage_only="" max_wait=15
  while [ $# -gt 0 ]; do
    case "$1" in
      -h | --help)
        usage
        exit 0
        ;;
      --with-ingress) with_ingress=1; shift ;;
      --stage-only) stage_only=1; shift ;;
      --max-wait)
        is_uint "${2:-}" || die "$EXIT_USAGE" "--max-wait needs a whole number of minutes"
        max_wait=$2
        shift 2
        ;;
      -*) die "$EXIT_USAGE" "unknown option: $1 (see --help)" ;;
      *)
        [ -z "$sha" ] || die "$EXIT_USAGE" "only one <sha> may be given"
        sha=$1
        shift
        ;;
    esac
  done
  [ -n "$sha" ] || {
    usage >&2
    exit "$EXIT_USAGE"
  }
  case "$sha" in
    *[!0-9a-f]*) die "$EXIT_USAGE" "<sha> must be a hex commit sha, got '$sha'" ;;
  esac
  [ "${#sha}" -ge 7 ] || die "$EXIT_USAGE" "<sha> must have at least 7 hex digits"

  local top full short export_dir tmp rc old ingress_rc=0
  top=$(git -C "$(dirname "$0")" rev-parse --show-toplevel) || die 1 "not inside a git checkout"
  log "fetching origin"
  git -C "$top" fetch --quiet origin || die 1 "git fetch origin failed"
  full=$(git -C "$top" rev-parse --verify --quiet "$sha^{commit}") || die "$EXIT_USAGE" "unknown commit: $sha"
  if ! git -C "$top" merge-base --is-ancestor "$full" origin/main; then
    die "$EXIT_USAGE" "$sha is not on origin/main; only main commits are deployed (merge the PR first). prod unchanged"
  fi
  short=${full:0:7}

  export_dir="$top/target/deploy-src-$short"
  if [ -f "$export_dir/DEPLOY_SHA" ] && [ "$(cat "$export_dir/DEPLOY_SHA")" = "$full" ]; then
    log "reusing exported source $export_dir"
  else
    log "exporting $full -> $export_dir"
    rm -rf "$export_dir"
    tmp="$export_dir.tmp.$$"
    rm -rf "$tmp"
    mkdir -p "$tmp"
    git -C "$top" archive --format=tar "$full" | tar -x -C "$tmp"
    printf '%s\n' "$full" >"$tmp/DEPLOY_SHA"
    mv "$tmp" "$export_dir"
  fi
  REMOTE_SCRIPT="$export_dir/scripts/prod-deploy.sh"
  [ -f "$REMOTE_SCRIPT" ] || die "$EXIT_USAGE" "$short predates scripts/prod-deploy.sh; deploy it manually"

  log "[1/4] stage $short"
  rc=0
  vm_run stage --sha "$short" || rc=$?
  [ "$rc" -eq 0 ] || exit "$rc"
  if [ -n "$stage_only" ]; then
    log "STAGED $short as agentsd.next; nothing restarted. Deploy with: scripts/prod-deploy.sh $short${with_ingress:+ --with-ingress}"
    exit 0
  fi

  log "[2/4] wait for idle worker (max ${max_wait} min)"
  rc=0
  vm_run wait-idle --max-wait-secs "$((max_wait * 60))" || rc=$?
  [ "$rc" -eq 0 ] || exit "$rc"

  old=$(vm_run current-sha)
  old=${old##*$'\n'}
  [ -n "$old" ] || old=unknown

  log "[3/4] swap agentsd ($old -> $short)"
  rc=0
  vm_run swap --sha "$short" || rc=$?
  [ "$rc" -eq 0 ] || exit "$rc"

  if [ -n "$with_ingress" ]; then
    log "[4/4] restart agents-ingress"
    vm_run restart-ingress || ingress_rc=$?
  else
    log "[4/4] agents-ingress left running (no --with-ingress)"
  fi

  vm_run report --sha "$short" --old "$old"
  if [ "$ingress_rc" -ne 0 ]; then
    die "$ingress_rc" "agentsd deployed $short, but agents-ingress failed to restart"
  fi
  log "DEPLOYED $short"
}

if [ "${1:-}" = "--vm" ]; then
  shift
  vm_main "$@"
else
  host_main "$@"
fi
