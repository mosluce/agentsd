#!/usr/bin/env bash
# Blind tests for scripts/prod-deploy.sh, written from the deploy-hygiene spec
# (specs/prod-deployment/spec.md), design D1-D3 and the script's --help/header.
#
# Everything runs locally: systemctl, journalctl, sudo, limactl, cargo,
# timeout and install are stubs on PATH; the "VM" is a temp directory tree.
# Never touches a real VM.
#
# Usage: bash scripts/tests/prod-deploy.blind.test.sh
set -uo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
SRC_SCRIPT="$HERE/../prod-deploy.sh"
ROOT=$(mktemp -d "${TMPDIR:-/tmp}/prod-deploy-blind.XXXXXX")
trap 'rm -rf "$ROOT"' EXIT

PASS=0
FAIL=0
FAILED_NAMES=""

ok() { PASS=$((PASS + 1)); printf '  ok   %s\n' "$1"; }
bad() {
  FAIL=$((FAIL + 1))
  FAILED_NAMES="$FAILED_NAMES
  - $CUR_TEST: $1"
  printf '  FAIL %s\n' "$1"
}
check() { # check <desc> <cmd...>
  local desc=$1
  shift
  if "$@"; then ok "$desc"; else bad "$desc"; fi
}
eq() { [ "$1" = "$2" ] || { printf '       expected [%s] got [%s]\n' "$2" "$1"; return 1; }; }

# ---------------------------------------------------------------------------
# Stubs (shared directory, behaviour driven by $STATE files / env)
# ---------------------------------------------------------------------------
STUBS="$ROOT/stubs"
mkdir -p "$STUBS"

# Noise journal: many lines before AND after the success line so that a
# `journalctl | grep -q` under pipefail would hit SIGPIPE.
NOISE="$ROOT/noise.txt"
i=0
while [ $i -lt 3000 ]; do
  printf 'Nov 20 10:00:00 agents-prod agentsd[1]: INFO noise line %d lorem ipsum dolor sit amet\n' $i
  i=$((i + 1))
done >"$NOISE"
BIGNOISE="$ROOT/bignoise.txt"
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30; do
  cat "$NOISE"
done >"$BIGNOISE"

cat >"$STUBS/sudo" <<'EOF'
#!/usr/bin/env bash
# Drop sudo options and run the command as the current user.
while [ $# -gt 0 ]; do
  case "$1" in
    -u|-g) shift 2 ;;
    --) shift; break ;;
    -*) shift ;;
    *) break ;;
  esac
done
exec "$@"
EOF

cat >"$STUBS/timeout" <<'EOF'
#!/usr/bin/env bash
# Ignore options and duration, run the command.
while [ $# -gt 0 ]; do
  case "$1" in
    -s|-k|--signal|--kill-after) shift 2 ;;
    -*) shift ;;
    *) break ;;
  esac
done
shift
exec "$@"
EOF

cat >"$STUBS/install" <<'EOF'
#!/usr/bin/env bash
# Drop owner/group options (we are not root), keep the rest.
args=()
while [ $# -gt 0 ]; do
  case "$1" in
    -o|-g) shift 2 ;;
    *) args+=("$1"); shift ;;
  esac
done
exec /usr/bin/install "${args[@]}"
EOF

cat >"$STUBS/sha256sum" <<'EOF'
#!/usr/bin/env bash
exec shasum -a 256 "$@"
EOF

cat >"$STUBS/limactl" <<'EOF'
#!/usr/bin/env bash
# limactl shell <vm> [--workdir x] -- cmd...  -> run cmd locally
echo "limactl $*" >>"$STATE/limactl.log"
[ "${1:-}" = "shell" ] || { echo "limactl stub: unsupported $*" >&2; exit 99; }
shift
while [ $# -gt 0 ] && [ "$1" != "--" ]; do shift; done
[ "${1:-}" = "--" ] && shift
exec "$@"
EOF

cat >"$STUBS/cargo" <<'EOF'
#!/usr/bin/env bash
echo "cargo $*" >>"$STATE/cargo.log"
case "${1:-}" in
  deny)
    echo deny >>"$STATE/cargo-deny.count"
    exit "${STUB_DENY_RC:-0}"
    ;;
  build)
    echo build >>"$STATE/cargo-build.count"
    [ "${STUB_BUILD_RC:-0}" = 0 ] || exit "$STUB_BUILD_RC"
    td=${CARGO_TARGET_DIR:-}
    prev=""
    for a in "$@"; do
      if [ "$prev" = "--target-dir" ]; then td=$a; fi
      case "$a" in --target-dir=*) td=${a#--target-dir=} ;; esac
      prev=$a
    done
    [ -n "$td" ] || td=target
    mkdir -p "$td/release"
    n=$(wc -l <"$STATE/cargo-build.count" | tr -d ' ')
    if [ "${STUB_BUILD_BROKEN:-0}" = 1 ]; then
      printf 'BROKEN-agentsd-build-%s\n' "$n" >"$td/release/agentsd"
    else
      printf 'new-agentsd-build-%s\n' "$n" >"$td/release/agentsd"
    fi
    chmod +x "$td/release/agentsd"
    exit 0
    ;;
  *) exit 0 ;;
esac
EOF

cat >"$STUBS/systemctl" <<'EOF'
#!/usr/bin/env bash
# Simulated systemd. A restart/start of the worker unit "runs" the current
# binary: a BROKEN binary writes a marker row into the DB (like a migration)
# and never logs the ready line.
echo "systemctl $*" >>"$STATE/systemctl.log"
quiet=""
args=()
for a in "$@"; do
  case "$a" in
    -q|--quiet) quiet=1 ;;
    --no-pager|--no-block|--no-ask-password) ;;
    *) args+=("$a") ;;
  esac
done
cmd=${args[0]:-}
unit=${args[1]:-}
unit=${unit%.service}
worker=${WORKER_UNIT:-agentsd}
ingress=${INGRESS_UNIT:-agents-ingress}
start_unit() {
  local u=$1
  if [ "$u" = "$worker" ]; then
    if grep -q BROKEN "$BIN_DIR/agentsd" 2>/dev/null; then
      sqlite3 "$DB" "INSERT INTO marker(note) VALUES ('written-by-broken-new-version');"
      echo failed >"$STATE/state-$u"
      cat "$NOISE" >"$STATE/journal-$u"
      echo "Nov 20 10:00:01 agents-prod agentsd[2]: Error: migration failed" >>"$STATE/journal-$u"
    else
      echo active >"$STATE/state-$u"
      { cat "$NOISE"
        echo 'Nov 20 10:00:01 agents-prod agentsd[2]: INFO agentsd is running'
        cat "$BIGNOISE"; } >"$STATE/journal-$u"
    fi
  elif [ "$u" = "$ingress" ]; then
    if [ "${STUB_INGRESS_FAIL:-0}" = 1 ]; then
      echo failed >"$STATE/state-$u"
      cat "$NOISE" >"$STATE/journal-$u"
    else
      echo active >"$STATE/state-$u"
      { cat "$NOISE"
        echo 'Nov 20 10:00:01 agents-prod agentsd[3]: INFO agentsd ingress is running'
        cat "$NOISE"
        echo 'Nov 20 10:00:02 agents-prod agentsd[3]: INFO shared bot connected'
        cat "$BIGNOISE"; } >"$STATE/journal-$u"
    fi
  else
    echo active >"$STATE/state-$u"
    : >"$STATE/journal-$u"
  fi
}
case "$cmd" in
  restart|start|try-restart|reload-or-restart)
    echo "$cmd $unit" >>"$STATE/events.log"
    start_unit "$unit"
    ;;
  stop)
    echo "stop $unit" >>"$STATE/events.log"
    echo inactive >"$STATE/state-$unit"
    ;;
  is-active)
    s=$(cat "$STATE/state-$unit" 2>/dev/null || echo active)
    [ -n "$quiet" ] || echo "$s"
    [ "$s" = active ]
    ;;
  is-failed)
    s=$(cat "$STATE/state-$unit" 2>/dev/null || echo active)
    [ -n "$quiet" ] || echo "$s"
    [ "$s" = failed ]
    ;;
  show)
    s=$(cat "$STATE/state-$unit" 2>/dev/null || echo active)
    echo "ActiveState=$s"
    ;;
  daemon-reload|reset-failed|status) exit 0 ;;
  *) exit 0 ;;
esac
EOF

cat >"$STUBS/journalctl" <<'EOF'
#!/usr/bin/env bash
# Print the simulated journal of the requested unit (ignores --since: the
# journal file is rewritten on every (re)start).
echo "journalctl $*" >>"$STATE/journalctl.log"
unit=""
while [ $# -gt 0 ]; do
  case "$1" in
    -u|--unit) unit=$2; shift 2 ;;
    --unit=*) unit=${1#--unit=}; shift ;;
    -u*) unit=${1#-u}; shift ;;
    *) shift ;;
  esac
done
unit=${unit%.service}
cat "$STATE/journal-$unit" 2>/dev/null || true
EOF

chmod +x "$STUBS"/*
export NOISE BIGNOISE

# ---------------------------------------------------------------------------
# Per-test fake VM
# ---------------------------------------------------------------------------
OLD_SHA=aaaaaaa
OLD_BIN='old-agentsd-binary'

now_minus() { date -u -v-"$1"S +%Y-%m-%dT%H:%M:%S.000000+00:00; }

setup_vm() { # setup_vm <name>
  CUR_TEST=$1
  printf '\n== %s\n' "$1"
  T="$ROOT/t-$1"
  export STATE="$T/state"
  export HOME="$T/home"
  export BIN_DIR="$T/bin"
  export DB="$T/data/agents.db"
  export BACKUP_DIR="$T/backups"
  export CFG="$T/agents.toml"
  export BUILD_TARGET="$T/target-prod-main"
  export DB_USER="$(id -un)"
  export IDLE_POLL_SECS=1
  export START_TIMEOUT_SECS=4
  export START_POLL_SECS=1
  export WORKER_UNIT=agentsd
  export INGRESS_UNIT=agents-ingress
  export LIMACTL="$STUBS/limactl"
  export VM=agents-prod-test
  unset STUB_DENY_RC STUB_BUILD_RC STUB_BUILD_BROKEN STUB_INGRESS_FAIL
  mkdir -p "$STATE" "$HOME/.cargo/bin" "$BIN_DIR" "$T/data" "$BACKUP_DIR"
  cp "$STUBS/cargo" "$HOME/.cargo/bin/cargo"
  printf '%s\n' "$OLD_BIN" >"$BIN_DIR/agentsd"
  chmod +x "$BIN_DIR/agentsd"
  printf '%s\n' "$OLD_SHA" >"$BIN_DIR/agentsd.sha"
  printf '[limits]\nrun_timeout_secs = 600\n' >"$CFG"
  sqlite3 "$DB" "
    CREATE TABLE runs(run_id TEXT PRIMARY KEY, agent_id TEXT, started_at TEXT NOT NULL, result TEXT);
    CREATE TABLE inbound_events(id INTEGER PRIMARY KEY, state TEXT NOT NULL, received_at TEXT);
    CREATE TABLE marker(note TEXT);
    INSERT INTO runs VALUES ('r-old', 'a1', '$(now_minus 7200)', 'reply');
    INSERT INTO inbound_events(state) VALUES ('done');
    INSERT INTO inbound_events(state) VALUES ('skipped');
    INSERT INTO marker(note) VALUES ('original');"
  echo active >"$STATE/state-agentsd"
  echo active >"$STATE/state-agents-ingress"
  : >"$STATE/events.log"
  : >"$STATE/cargo-build.count"
  : >"$STATE/cargo-deny.count"
  : >"$STATE/limactl.log"
  export PATH="$STUBS:/usr/bin:/bin:/usr/sbin:/sbin:/opt/local/bin:/usr/local/bin:/opt/homebrew/bin"
}

vm() { bash "$SRC_SCRIPT" --vm "$@"; }

# The stage step builds from the exported tree it lives in (DEPLOY_SHA marker
# = full sha), so run it from a fake export, like the host does.
vm_stage() { # vm_stage (uses MAIN_SHA / MAIN_SHORT)
  local ex="$T/export"
  if [ ! -d "$ex" ]; then
    mkdir -p "$ex/scripts"
    cp "$SRC_SCRIPT" "$ex/scripts/prod-deploy.sh"
    printf '%s\n' "$MAIN_SHA" >"$ex/DEPLOY_SHA"
  fi
  (cd "$ex" && bash "$ex/scripts/prod-deploy.sh" --vm stage --sha "$MAIN_SHORT")
}

stage_fake_next() { # stage_fake_next <sha> [broken]
  if [ "${2:-}" = broken ]; then
    printf 'BROKEN-next\n' >"$BIN_DIR/agentsd.next"
  else
    printf 'new-agentsd-next\n' >"$BIN_DIR/agentsd.next"
  fi
  chmod +x "$BIN_DIR/agentsd.next"
  printf '%s\n' "$1" >"$BIN_DIR/agentsd.next.sha"
}

bin_content() { cat "$BIN_DIR/agentsd" 2>/dev/null; }
sha_content() { tr -d ' \n' <"$BIN_DIR/agentsd.sha" 2>/dev/null; }
marker_rows() { sqlite3 "$DB" "SELECT group_concat(note, ',') FROM marker;"; }
build_count() { wc -l <"$STATE/cargo-build.count" | tr -d ' '; }
ingress_restarts() { grep -cE '^(restart|start|try-restart|reload-or-restart) agents-ingress$' "$STATE/events.log" | tr -d ' '; }
worker_restarts() { grep -cE '^(restart|start) agentsd$' "$STATE/events.log" | tr -d ' '; }

# ---------------------------------------------------------------------------
# Host-side git fixture: bare origin + clone holding a copy of the script
# ---------------------------------------------------------------------------
GITROOT="$ROOT/git"
mkdir -p "$GITROOT"
git init -q --bare "$GITROOT/origin.git"
git -C "$GITROOT/origin.git" symbolic-ref HEAD refs/heads/main
git init -q "$GITROOT/work"
W="$GITROOT/work"
git -C "$W" checkout -q -b main
git -C "$W" config user.email test@example.invalid
git -C "$W" config user.name test
git -C "$W" config commit.gpgsign false
mkdir -p "$W/scripts"
cp "$SRC_SCRIPT" "$W/scripts/prod-deploy.sh"
echo "fixture" >"$W/README"
git -C "$W" add -A
git -C "$W" commit -q -m "main commit"
git -C "$W" remote add origin "$GITROOT/origin.git"
git -C "$W" push -q origin main
MAIN_SHA=$(git -C "$W" rev-parse HEAD)
MAIN_SHORT=$(git -C "$W" rev-parse --short=7 HEAD)
git -C "$W" checkout -q -b feature
echo "feature" >"$W/feature.txt"
git -C "$W" add -A
git -C "$W" commit -q -m "feature commit"
FEATURE_SHA=$(git -C "$W" rev-parse HEAD)
git -C "$W" checkout -q main

host() { (cd "$W" && bash "$W/scripts/prod-deploy.sh" "$@"); }

# sha recorded must name the commit: equal, or a prefix of the full sha (>=7)
sha_names() { # sha_names <recorded> <full>
  local r=$1 full=$2
  [ ${#r} -ge 7 ] && case "$full" in "$r"*) return 0 ;; esac
  printf '       recorded sha [%s] does not name %s\n' "$r" "$full"
  return 1
}

# ===========================================================================
# Requirement: only deploy commits on main
# ===========================================================================
setup_vm host_feature_commit_refused
rm -rf "$W/target"
out=$(host "$FEATURE_SHA" 2>&1); rc=$?
check "feature commit exits 2" eq "$rc" 2
check "refusal explains origin/main" eval 'printf "%s" "$out" | grep -qi "main"'
check "nothing exported (no target/deploy-src-*)" eval '! ls -d "$W"/target/deploy-src-* >/dev/null 2>&1'
check "limactl never called" eval '[ ! -s "$STATE/limactl.log" ]'
check "binary unchanged" eq "$(bin_content)" "$OLD_BIN"
check "sha unchanged" eq "$(sha_content)" "$OLD_SHA"
check "no build" eq "$(build_count)" 0

setup_vm host_bad_args
out=$(host 2>&1); rc=$?
check "missing sha exits 2" eq "$rc" 2
out=$(host "$MAIN_SHA" --bogus 2>&1); rc=$?
check "unknown option exits 2" eq "$rc" 2
out=$(host "$MAIN_SHA" --max-wait abc 2>&1); rc=$?
check "non-numeric --max-wait exits 2" eq "$rc" 2
check "limactl never called on bad args" eval '[ ! -s "$STATE/limactl.log" ]'

# ===========================================================================
# Requirement: supply-chain audit before build
# ===========================================================================
setup_vm vm_stage_deny_fails
export STUB_DENY_RC=1
out=$(vm_stage 2>&1); rc=$?
check "stage exits 6 when cargo deny fails" eq "$rc" 6
check "cargo deny was run" eval '[ "$(wc -l <"$STATE/cargo-deny.count" | tr -d " ")" -ge 1 ]'
check "deny ran with advisories sources bans licenses" eval 'grep -q "deny check.*advisories.*sources.*bans.*licenses" "$STATE/cargo.log"'
check "no build after audit failure" eq "$(build_count)" 0
check "no agentsd.next" eval '[ ! -e "$BIN_DIR/agentsd.next" ]'
check "prod binary unchanged" eq "$(bin_content)" "$OLD_BIN"
check "no service restarted" eq "$(worker_restarts)" 0

setup_vm host_deny_fails
export STUB_DENY_RC=1
out=$(host "$MAIN_SHA" 2>&1); rc=$?
check "host deploy exits 6 when audit fails" eq "$rc" 6
check "no agentsd.next" eval '[ ! -e "$BIN_DIR/agentsd.next" ]'
check "binary unchanged" eq "$(bin_content)" "$OLD_BIN"
check "sha unchanged" eq "$(sha_content)" "$OLD_SHA"
check "agentsd not restarted" eq "$(worker_restarts)" 0
check "DB unchanged" eq "$(marker_rows)" original

setup_vm vm_stage_build_fails
export STUB_BUILD_RC=101
out=$(vm_stage 2>&1); rc=$?
check "stage exits 6 when build fails" eq "$rc" 6
check "no agentsd.next after build failure" eval '[ ! -e "$BIN_DIR/agentsd.next" ]'
check "prod binary unchanged" eq "$(bin_content)" "$OLD_BIN"

setup_vm vm_stage_ok
out=$(vm_stage 2>&1); rc=$?
check "stage exits 0" eq "$rc" 0
check "deny ran before build" eval 'awk "/cargo deny/{d=NR} /cargo build/{b=NR} END{exit !(d && b && d<b)}" "$STATE/cargo.log"'
check "build uses --release --locked" eval 'grep -q "build.*--release.*--locked\|build.*--locked.*--release" "$STATE/cargo.log"'
check "agentsd.next staged" eval 'grep -q new-agentsd-build "$BIN_DIR/agentsd.next"'
check "agentsd.next.sha names the sha" sha_names "$(tr -d ' \n' <"$BIN_DIR/agentsd.next.sha" 2>/dev/null)" "$MAIN_SHA"
check "prod binary untouched by stage" eq "$(bin_content)" "$OLD_BIN"
check "nothing restarted by stage" eq "$(worker_restarts)" 0
out=$(vm_stage 2>&1); rc=$?
check "second stage of same sha exits 0" eq "$rc" 0
check "second stage did not rebuild" eq "$(build_count)" 1

# ===========================================================================
# Requirement: wait for the worker to be idle
# ===========================================================================
setup_vm vm_wait_idle_when_idle
out=$(vm wait-idle --max-wait-secs 0 2>&1); rc=$?
check "idle DB returns 0 immediately" eq "$rc" 0

setup_vm vm_wait_run_in_progress
sqlite3 "$DB" "INSERT INTO runs VALUES ('r-live', 'a1', '$(now_minus 40)', 'running');"
start=$(date +%s)
vm wait-idle --max-wait-secs 30 >"$T/wait.out" 2>&1 &
wpid=$!
sleep 3
still_waiting=no
kill -0 "$wpid" 2>/dev/null && still_waiting=yes
sqlite3 "$DB" "UPDATE runs SET result='reply' WHERE run_id='r-live';"
wait "$wpid"; rc=$?
elapsed=$(( $(date +%s) - start ))
check "still waiting while a 40s-old run is running" eq "$still_waiting" yes
check "returns 0 after the run finished" eq "$rc" 0
check "returned well before max wait (${elapsed}s)" eval '[ "$elapsed" -lt 20 ]'

setup_vm vm_wait_stale_run
sqlite3 "$DB" "INSERT INTO runs VALUES ('r-stale', 'a1', '$(now_minus 3600)', 'running');"
out=$(vm wait-idle --max-wait-secs 0 2>&1); rc=$?
check "stale running row (1h old, timeout 600s) not waited on" eq "$rc" 0

setup_vm vm_wait_stale_respects_config_timeout
# run_timeout raised to 7200s: a 1h-old running row may still be live.
printf '[limits]\nrun_timeout_secs = 7200\n' >"$CFG"
sqlite3 "$DB" "INSERT INTO runs VALUES ('r-long', 'a1', '$(now_minus 3600)', 'running');"
out=$(vm wait-idle --max-wait-secs 2 2>&1); rc=$?
check "1h-old run with run_timeout 7200 blocks idle (exit 3)" eq "$rc" 3

setup_vm vm_wait_claimed_inbound
sqlite3 "$DB" "INSERT INTO inbound_events(state) VALUES ('claimed');"
out=$(vm wait-idle --max-wait-secs 2 2>&1); rc=$?
check "claimed inbound event blocks idle (exit 3)" eq "$rc" 3
sqlite3 "$DB" "DELETE FROM inbound_events WHERE state='claimed'; INSERT INTO inbound_events(state) VALUES ('pending');"
out=$(vm wait-idle --max-wait-secs 0 2>&1); rc=$?
check "pending (not claimed) inbound event does not block" eq "$rc" 0

setup_vm vm_wait_timeout
sqlite3 "$DB" "INSERT INTO runs VALUES ('r-live', 'a1', '$(now_minus 10)', 'running');"
start=$(date +%s)
out=$(vm wait-idle --max-wait-secs 3 2>&1); rc=$?
elapsed=$(( $(date +%s) - start ))
check "wait timeout exits 3" eq "$rc" 3
check "waited roughly max-wait (${elapsed}s)" eval '[ "$elapsed" -ge 2 ] && [ "$elapsed" -le 15 ]'

setup_vm host_wait_timeout_prod_unchanged
sqlite3 "$DB" "INSERT INTO runs VALUES ('r-live', 'a1', '$(now_minus 10)', 'running');"
out=$(host "$MAIN_SHA" --max-wait 0 2>&1); rc=$?
check "host deploy exits 3 on idle timeout" eq "$rc" 3
check "binary unchanged" eq "$(bin_content)" "$OLD_BIN"
check "sha unchanged" eq "$(sha_content)" "$OLD_SHA"
check "DB unchanged" eq "$(marker_rows)" original
check "agentsd not restarted" eq "$(worker_restarts)" 0
check "ingress not restarted" eq "$(ingress_restarts)" 0
check "agentsd.next kept for a later switch" eval '[ -e "$BIN_DIR/agentsd.next" ]'

# ===========================================================================
# Requirement: backup, swap, rollback (VM step)
# ===========================================================================
setup_vm vm_swap_success
stage_fake_next "$MAIN_SHORT"
out=$(vm swap --sha "$MAIN_SHORT" 2>&1); rc=$?
check "swap exits 0" eq "$rc" 0
check "binary is the staged one" eq "$(bin_content)" new-agentsd-next
check "agentsd.sha = new sha" sha_names "$(sha_content)" "$MAIN_SHA"
check "previous binary backed up as agentsd.prev-$OLD_SHA" eval '[ "$(cat "$BIN_DIR/agentsd.prev-$OLD_SHA" 2>/dev/null)" = "$OLD_BIN" ]'
check "previous sha backed up as agentsd.prev-$OLD_SHA.sha" eval '[ "$(tr -d " \n" <"$BIN_DIR/agentsd.prev-$OLD_SHA.sha" 2>/dev/null)" = "$OLD_SHA" ]'
dbb=$(ls "$BACKUP_DIR"/pre-deploy-*.db 2>/dev/null | head -1)
check "DB backup pre-deploy-<sha>.db exists" eval '[ -n "$dbb" ]'
check "DB backup is named by the new sha" eval 'case "$dbb" in *pre-deploy-"$MAIN_SHORT"*.db) true ;; *) false ;; esac'
check "DB backup holds the data" eval '[ "$(sqlite3 "$dbb" "SELECT note FROM marker;" 2>/dev/null)" = original ]'
check "report mentions backup location" eval 'printf "%s" "$out" | grep -q "$BACKUP_DIR"'
check "agentsd restarted exactly once" eq "$(worker_restarts)" 1
check "ingress not restarted by swap" eq "$(ingress_restarts)" 0

setup_vm vm_swap_failing_start_rolls_back
stage_fake_next "$MAIN_SHORT" broken
out=$(vm swap --sha "$MAIN_SHORT" 2>&1); rc=$?
check "failed start exits 4" eq "$rc" 4
check "binary restored" eq "$(bin_content)" "$OLD_BIN"
check "sha restored" eq "$(sha_content)" "$OLD_SHA"
check "DB restored (marker row from new version gone)" eq "$(marker_rows)" original
check "no stale -wal/-shm left" eval '[ ! -e "$DB-wal" ] && [ ! -e "$DB-shm" ]'
check "old version running again" eq "$(cat "$STATE/state-agentsd")" active
check "output says ROLLED_BACK" eval 'printf "%s" "$out" | grep -q ROLLED_BACK'
check "ingress untouched" eq "$(ingress_restarts)" 0

# ===========================================================================
# Full host flow
# ===========================================================================
setup_vm host_deploy_success_default
out=$(host "$MAIN_SHA" 2>&1); rc=$?
check "deploy exits 0" eq "$rc" 0
check "agentsd.sha = deployed sha" sha_names "$(sha_content)" "$MAIN_SHA"
check "binary is the new build" eval 'grep -q new-agentsd-build "$BIN_DIR/agentsd"'
check "prev binary backup named by old sha" eval '[ "$(cat "$BIN_DIR/agentsd.prev-$OLD_SHA" 2>/dev/null)" = "$OLD_BIN" ]'
check "DB backup exists" eval 'ls "$BACKUP_DIR"/pre-deploy-*.db >/dev/null 2>&1'
check "exported to target/deploy-src-*" eval 'ls -d "$W"/target/deploy-src-* >/dev/null 2>&1'
check "default deploy never restarts agents-ingress" eq "$(ingress_restarts)" 0
check "agentsd restarted once" eq "$(worker_restarts)" 1
check "output names the deployed sha" eval 'printf "%s" "$out" | grep -q "$MAIN_SHORT"'
check "output lists backup location" eval 'printf "%s" "$out" | grep -q "$BACKUP_DIR"'
check "limactl targeted VM from env" eval 'grep -q "shell $VM" "$STATE/limactl.log"'

setup_vm host_stage_only_then_deploy
out=$(host "$MAIN_SHA" --stage-only 2>&1); rc=$?
check "stage-only exits 0" eq "$rc" 0
check "stage-only built once" eq "$(build_count)" 1
check "stage-only restarted nothing" eval '[ "$(worker_restarts)" = 0 ] && [ "$(ingress_restarts)" = 0 ]'
check "stage-only left prod binary" eq "$(bin_content)" "$OLD_BIN"
check "stage-only left prod sha" eq "$(sha_content)" "$OLD_SHA"
check "stage-only produced agentsd.next" eval '[ -e "$BIN_DIR/agentsd.next" ]'
out=$(host "$MAIN_SHA" 2>&1); rc=$?
check "deploy after stage-only exits 0" eq "$rc" 0
check "no second build" eq "$(build_count)" 1
check "deployed sha recorded" sha_names "$(sha_content)" "$MAIN_SHA"

setup_vm host_with_ingress_success
out=$(host "$MAIN_SHA" --with-ingress 2>&1); rc=$?
check "--with-ingress exits 0" eq "$rc" 0
check "ingress restarted once" eq "$(ingress_restarts)" 1
check "ingress restarted after agentsd" eval 'awk "/^restart agentsd\$|^start agentsd\$/{w=NR} /agents-ingress\$/ && /^(restart|start)/{i=NR} END{exit !(w && i && w<i)}" "$STATE/events.log"'
check "worker readiness checked before ingress restart" eval 'awk "/journalctl.*agentsd( |\$)/ && !/ingress/{j=NR} END{exit !j}" "$STATE/journalctl.log"'

setup_vm host_with_ingress_worker_fails
export STUB_BUILD_BROKEN=1
out=$(host "$MAIN_SHA" --with-ingress 2>&1); rc=$?
check "broken worker + --with-ingress exits 4" eq "$rc" 4
check "ingress NOT restarted when worker failed" eq "$(ingress_restarts)" 0
check "binary restored" eq "$(bin_content)" "$OLD_BIN"
check "sha restored" eq "$(sha_content)" "$OLD_SHA"
check "DB restored" eq "$(marker_rows)" original

setup_vm host_ingress_fails_keeps_worker
export STUB_INGRESS_FAIL=1
out=$(host "$MAIN_SHA" --with-ingress 2>&1); rc=$?
check "ingress failure exits 5" eq "$rc" 5
check "worker keeps new version" sha_names "$(sha_content)" "$MAIN_SHA"
check "worker binary is new build" eval 'grep -q new-agentsd-build "$BIN_DIR/agentsd"'

setup_vm host_failing_start_restores
export STUB_BUILD_BROKEN=1
out=$(host "$MAIN_SHA" 2>&1); rc=$?
check "failing start exits 4" eq "$rc" 4
check "binary restored" eq "$(bin_content)" "$OLD_BIN"
check "sha restored" eq "$(sha_content)" "$OLD_SHA"
check "DB restored (marker removed)" eq "$(marker_rows)" original
check "old agentsd active" eq "$(cat "$STATE/state-agentsd")" active

# ===========================================================================
# SIGPIPE lesson: success line buried in a big journal under pipefail
# ===========================================================================
setup_vm vm_swap_big_journal
stage_fake_next "$MAIN_SHORT"
# The systemctl stub already surrounds the ready line with ~3000 lines before
# and ~90000 after; make sure it is big enough to overflow a pipe buffer.
check "journal fixture is larger than a pipe buffer" eval '[ "$(wc -c <"$BIGNOISE")" -gt 1000000 ]'
out=$(vm swap --sha "$MAIN_SHORT" 2>&1); rc=$?
check "ready line in big journal counts as success (exit 0)" eq "$rc" 0
check "no rollback happened" eval '! printf "%s" "$out" | grep -q ROLLED_BACK'
check "new sha kept" sha_names "$(sha_content)" "$MAIN_SHA"

# ---------------------------------------------------------------------------
printf '\n%d passed, %d failed\n' "$PASS" "$FAIL"
if [ "$FAIL" -ne 0 ]; then
  printf 'Failures:%s\n' "$FAILED_NAMES"
  exit 1
fi
