#!/usr/bin/env bash
# Tests for scripts/prod-deploy.sh. Self-contained: everything lives in a temp
# dir; systemctl, journalctl, sudo, limactl and cargo are PATH stubs, the DB is
# a temp SQLite file and origin/main is a temp bare repo. Never touches a VM.
#
# Run: bash scripts/tests/prod-deploy.test.sh
# Needs: git, sqlite3. Works with macOS bash 3.2.
set -uo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
SCRIPT_SRC="$HERE/../prod-deploy.sh"
[ -f "$SCRIPT_SRC" ] || {
  echo "missing $SCRIPT_SRC" >&2
  exit 1
}
command -v sqlite3 >/dev/null || {
  echo "sqlite3 is required" >&2
  exit 1
}

T=$(mktemp -d "${TMPDIR:-/tmp}/prod-deploy-test.XXXXXX")
trap 'rm -rf "$T"' EXIT
export HOME="$T/home"
export FAKE="$T/fake"
STUB="$T/stub"
mkdir -p "$HOME" "$FAKE" "$STUB"
export PATH="$STUB:$PATH"
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.invalid
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.invalid
export GIT_CONFIG_NOSYSTEM=1

# --- stubs -----------------------------------------------------------------

cat >"$STUB/sudo" <<'EOF'
#!/usr/bin/env bash
# Run the command as the current user, ignoring -u <user> and other flags.
while [ $# -gt 0 ]; do
  case "$1" in
    -u | -g) shift 2 ;;
    -*) shift ;;
    *) break ;;
  esac
done
exec "$@"
EOF

cat >"$STUB/limactl" <<'EOF'
#!/usr/bin/env bash
# `limactl shell <vm> -- cmd...` -> run cmd locally.
echo "limactl $*" >>"$FAKE/calls.log"
while [ $# -gt 0 ] && [ "$1" != "--" ]; do shift; done
shift
exec "$@"
EOF

cat >"$STUB/cargo" <<'EOF'
#!/usr/bin/env bash
echo "cargo $*" >>"$FAKE/calls.log"
case "$1" in
  deny) exit "${FAKE_DENY_RC:-0}" ;;
  build)
    mkdir -p "$CARGO_TARGET_DIR/release"
    printf 'fake-agentsd %s %s\n' "$(head -c 7 DEPLOY_SHA)" "${FAKE_BUILD_KIND:-good}" >"$CARGO_TARGET_DIR/release/agentsd"
    ;;
esac
EOF

cat >"$STUB/systemctl" <<'EOF'
#!/usr/bin/env bash
# Fake systemd: unit state in $FAKE/state-<unit>, journal in $FAKE/journal
# as "<YYYY-mm-dd HH:MM:SS>\t<unit>\t<message>".
cmd=$1
unit=${2:-}
st="$FAKE/state-$unit"
[ "$cmd" = "is-active" ] || echo "systemctl $*" >>"$FAKE/calls.log"
jlog() { printf '%s\t%s\t%s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$unit" "$1" >>"$FAKE/journal"; }
start_unit() {
  case "$unit" in
    agentsd)
      if grep -q ' bad' "$BIN_DIR/agentsd"; then
        # Emulate a migration that ran before the new version crashed.
        sqlite3 "$DB" "CREATE TABLE IF NOT EXISTS migrated_by_bad (x)"
        jlog "Error: fake startup failure"
        echo failed >"$st"
      else
        jlog 'agentsd is running ingress_mode="external"'
        echo active >"$st"
      fi
      ;;
    agents-ingress)
      if [ -n "${FAKE_INGRESS_FAIL:-}" ]; then
        jlog "Error: fake ingress failure"
        echo failed >"$st"
      else
        jlog "agentsd ingress is running"
        [ -z "${FAKE_SHARED_BOT:-}" ] || jlog "shared bot connected"
        echo active >"$st"
      fi
      ;;
  esac
}
case "$cmd" in
  is-active)
    s=$(cat "$st" 2>/dev/null || echo inactive)
    echo "$s"
    [ "$s" = active ]
    ;;
  stop) echo inactive >"$st" ;;
  start | restart) start_unit ;;
  *) exit 1 ;;
esac
EOF

cat >"$STUB/journalctl" <<'EOF'
#!/usr/bin/env bash
unit="" since=""
while [ $# -gt 0 ]; do
  case "$1" in
    -u) unit=$2; shift 2 ;;
    --since) since=$2; shift 2 ;;
    -n | -o) shift 2 ;;
    *) shift ;;
  esac
done
[ -f "$FAKE/journal" ] || exit 0
awk -F '\t' -v u="$unit" -v s="$since" '$2 == u && (s == "" || $1 >= s) { print $3 }' "$FAKE/journal"
EOF
chmod +x "$STUB"/*

# --- temp git repo with origin/main -------------------------------------------

ORIGIN="$T/origin.git"
REPO="$T/repo"
git init -q --bare "$ORIGIN"
git init -q "$REPO"
(
  cd "$REPO" || exit 1
  git checkout -q -b main
  mkdir -p scripts
  cp "$SCRIPT_SRC" scripts/prod-deploy.sh
  printf '/target\n' >.gitignore
  git add -A && git commit -q -m c1
  echo two >two.txt && git add -A && git commit -q -m c2
  git remote add origin "$ORIGIN"
  git push -q origin main
  git checkout -q -b feature
  echo three >three.txt && git add -A && git commit -q -m c3
  git checkout -q main
) || {
  echo "git setup failed" >&2
  exit 1
}
C1=$(git -C "$REPO" rev-parse main~1)
C2=$(git -C "$REPO" rev-parse main)
C3=$(git -C "$REPO" rev-parse feature)
S1=${C1:0:7}
S2=${C2:0:7}

# --- fake prod -------------------------------------------------------------------

reset_prod() {
  rm -rf "$T/prod"
  mkdir -p "$T/prod/bin" "$T/prod/data" "$T/prod/backups" "$T/prod/build"
  export BIN_DIR="$T/prod/bin" DB="$T/prod/data/agents.db" BACKUP_DIR="$T/prod/backups"
  export CFG="$T/prod/agents.toml" BUILD_TARGET="$T/prod/build" DB_USER=agents
  export IDLE_POLL_SECS=1 START_TIMEOUT_SECS=3 START_POLL_SECS=1
  export LIMACTL="$STUB/limactl" VM=agents-test
  unset FAKE_DENY_RC FAKE_BUILD_KIND FAKE_INGRESS_FAIL FAKE_SHARED_BOT
  printf 'fake-agentsd 0000old good\n' >"$BIN_DIR/agentsd"
  printf '0000old\n' >"$BIN_DIR/agentsd.sha"
  printf '[server]\nrun_timeout_secs = 5\n\n[limits]\nrun_timeout_secs = 600\n' >"$CFG"
  sqlite3 "$DB" "CREATE TABLE runs (run_id TEXT, started_at TEXT, result TEXT);
    CREATE TABLE inbound_events (id INTEGER, state TEXT);
    INSERT INTO runs VALUES ('r0', '2026-01-01T00:00:00.000+00:00', 'ok');
    INSERT INTO inbound_events VALUES (1, 'done');"
  : >"$FAKE/calls.log"
  # Old journal lines must not count as a fresh start.
  printf '2026-01-01 00:00:00\tagentsd\tagentsd is running ingress_mode="external"\n' >"$FAKE/journal"
  printf '2026-01-01 00:00:00\tagents-ingress\tagentsd ingress is running\n' >>"$FAKE/journal"
  echo active >"$FAKE/state-agentsd"
  echo active >"$FAKE/state-agents-ingress"
}

add_run() { # <run_id> <age expression, e.g. '-40 seconds'>
  sqlite3 "$DB" "INSERT INTO runs VALUES ('$1', strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now', '$2'), 'running');"
}

OUT="$T/out.log"
RC=0
run_host() {
  RC=0
  (cd "$REPO" && /bin/bash scripts/prod-deploy.sh "$@") >"$OUT" 2>&1 || RC=$?
}
run_vm() {
  RC=0
  bash "$SCRIPT_SRC" --vm "$@" >"$OUT" 2>&1 || RC=$?
}

PASSES=0
FAILS=0
CASE=""
CASE_OK=1
begin() {
  CASE=$1
  CASE_OK=1
  reset_prod
}
check() { # <description> <command...>
  local d=$1
  shift
  if ! "$@"; then
    CASE_OK=0
    echo "    assertion failed: $d" >&2
  fi
}
end() {
  if [ "$CASE_OK" -eq 1 ]; then
    echo "PASS  $CASE"
    PASSES=$((PASSES + 1))
  else
    echo "FAIL  $CASE (exit $RC)"
    sed 's/^/    | /' "$OUT" >&2
    FAILS=$((FAILS + 1))
  fi
}

rc_is() { [ "$RC" -eq "$1" ]; }
out_has() { grep -qF -- "$1" "$OUT"; }
calls_has() { grep -qF -- "$1" "$FAKE/calls.log"; }
calls_lacks() { ! grep -qF -- "$1" "$FAKE/calls.log"; }
file_has() { grep -qF -- "$2" "$1" 2>/dev/null; }
builds() { grep -c '^cargo build' "$FAKE/calls.log" || true; }
prod_unchanged() {
  file_has "$BIN_DIR/agentsd" "0000old" && file_has "$BIN_DIR/agentsd.sha" "0000old" && calls_lacks "systemctl restart"
}
line_of() { grep -nF -- "$1" "$FAKE/calls.log" | head -n 1 | cut -d: -f1; }

# --- cases -----------------------------------------------------------------------

begin "usage: --help, missing sha, bad --max-wait"
run_host --help
check "--help exits 0" rc_is 0
check "--help lists --with-ingress" out_has "--with-ingress"
run_host
check "missing sha exits 2" rc_is 2
run_host "$C2" --max-wait soon
check "bad --max-wait exits 2" rc_is 2
end

begin "refuses a commit that is not on origin/main"
run_host "$C3"
check "exit 2" rc_is 2
check "explains why" out_has "not on origin/main"
check "never reached the VM" calls_lacks "limactl"
check "prod unchanged" prod_unchanged
end

begin "wait-idle: empty DB is idle"
run_vm wait-idle --max-wait-secs 0
check "exit 0" rc_is 0
check "reports idle" out_has "worker is idle"
end

begin "wait-idle: stale 'running' row is ignored"
add_run stale '-2 hours'
run_vm wait-idle --max-wait-secs 0
check "exit 0" rc_is 0
check "notes the stale row" out_has "ignoring 1 stale"
end

begin "wait-idle: run_timeout_secs is read from [limits]"
printf '[limits]\nrun_timeout_secs = 30\n' >"$CFG"
add_run r1 '-200 seconds'
run_vm wait-idle --max-wait-secs 0
check "200s-old run is stale with a 30s timeout" rc_is 0
check "notes the stale row" out_has "ignoring 1 stale"
end

begin "wait-idle: live run times out"
add_run live '-40 seconds'
run_vm wait-idle --max-wait-secs 0
check "exit 3" rc_is 3
check "says nothing changed" out_has "nothing was changed"
end

begin "wait-idle: claimed inbound event times out"
sqlite3 "$DB" "INSERT INTO inbound_events VALUES (2, 'claimed');"
run_vm wait-idle --max-wait-secs 0
check "exit 3" rc_is 3
check "counts the claimed event" out_has "1 claimed inbound event"
end

begin "wait-idle: waits for a live run to finish"
add_run live '-40 seconds'
(
  sleep 2
  sqlite3 "$DB" "UPDATE runs SET result = 'ok' WHERE run_id = 'live';"
) &
run_vm wait-idle --max-wait-secs 20
wait
check "exit 0" rc_is 0
check "was busy first" out_has "busy: 1 running run"
check "then idle" out_has "worker is idle"
end

begin "deploy: wait-idle timeout leaves prod unchanged"
add_run live '-40 seconds'
run_host "$C2" --max-wait 0
check "exit 3" rc_is 3
check "prod unchanged" prod_unchanged
check "agentsd.next stays staged" file_has "$BIN_DIR/agentsd.next.sha" "$S2"
check "no DB backup" test ! -e "$BACKUP_DIR/pre-deploy-$S2.db"
end

begin "deploy: audit failure installs nothing"
export FAKE_DENY_RC=1
run_host "$C2"
check "exit 6" rc_is 6
check "no build" test "$(builds)" -eq 0
check "no agentsd.next" test ! -e "$BIN_DIR/agentsd.next"
check "prod unchanged" prod_unchanged
end

begin "deploy: --stage-only, then deploy without rebuilding"
run_host "$C1" --stage-only
check "stage exit 0" rc_is 0
check "built once" test "$(builds)" -eq 1
check "audit ran" calls_has "cargo deny check advisories sources bans licenses"
check "staged sha" file_has "$BIN_DIR/agentsd.next.sha" "$S1"
check "no systemctl calls" calls_lacks "systemctl"
check "prod unchanged" prod_unchanged
run_host "$C1"
check "deploy exit 0" rc_is 0
check "reused the export" out_has "reusing exported source"
check "not rebuilt" test "$(builds)" -eq 1
check "build skipped" out_has "skipping audit and build"
check "new binary live" file_has "$BIN_DIR/agentsd" "fake-agentsd $S1 good"
check "sha recorded" file_has "$BIN_DIR/agentsd.sha" "$S1"
check "next consumed" test ! -e "$BIN_DIR/agentsd.next"
check "binary backup" file_has "$BIN_DIR/agentsd.prev-0000old" "0000old"
check "sha backup" file_has "$BIN_DIR/agentsd.prev-0000old.sha" "0000old"
check "DB backup" test -s "$BACKUP_DIR/pre-deploy-$S1.db"
check "agentsd restarted" calls_has "systemctl restart agentsd"
check "ingress untouched" calls_lacks "agents-ingress"
check "summary sha" out_has "deployed sha:   $S1"
check "summary sha256" out_has "binary sha256:"
check "rollback commands" out_has "sudo cp -p $BIN_DIR/agentsd.prev-0000old $BIN_DIR/agentsd"
check "backup totals" out_has "pre-deploy DB backups in $BACKUP_DIR: 1 file(s)"
check "final line" out_has "DEPLOYED $S1"
end

begin "deploy: failed start rolls back binary and DB"
export FAKE_BUILD_KIND=bad
run_host "$C2" --with-ingress
check "exit 4" rc_is 4
check "reports ROLLED_BACK" out_has "ROLLED_BACK"
check "old binary restored" file_has "$BIN_DIR/agentsd" "fake-agentsd 0000old good"
check "old sha restored" file_has "$BIN_DIR/agentsd.sha" "0000old"
check "DB restored (migration undone)" test -z "$(sqlite3 "$DB" "SELECT name FROM sqlite_master WHERE name = 'migrated_by_bad'")"
check "DB data kept" test "$(sqlite3 "$DB" "SELECT count(*) FROM runs")" -eq 1
check "old version running" file_has "$FAKE/state-agentsd" "active"
check "ingress not restarted" calls_lacks "restart agents-ingress"
end

begin "deploy: --with-ingress restarts ingress after the worker"
export FAKE_SHARED_BOT=1
printf '2026-01-01 00:00:01\tagents-ingress\tshared bot connected\n' >>"$FAKE/journal"
run_host "$C2" --with-ingress
check "exit 0" rc_is 0
check "worker restarted" calls_has "systemctl restart agentsd"
check "ingress restarted" calls_has "systemctl restart agents-ingress"
check "worker first" test "$(line_of "restart agentsd")" -lt "$(line_of "restart agents-ingress")"
check "final line" out_has "DEPLOYED $S2"
end

begin "deploy: ingress failure does not roll back the worker"
export FAKE_INGRESS_FAIL=1
run_host "$C2" --with-ingress
check "exit 5" rc_is 5
check "worker keeps new binary" file_has "$BIN_DIR/agentsd" "fake-agentsd $S2 good"
check "no worker rollback" calls_lacks "systemctl stop agentsd"
check "summary still printed" out_has "deployed sha:   $S2"
end

begin "deploy: ingress must reconnect the shared bot if it had one"
printf '2026-01-01 00:00:01\tagents-ingress\tshared bot connected\n' >>"$FAKE/journal"
run_host "$C2" --with-ingress
check "exit 5" rc_is 5
check "names the missing line" out_has "shared bot connected"
check "worker keeps new binary" file_has "$BIN_DIR/agentsd" "fake-agentsd $S2 good"
end

echo
echo "$PASSES passed, $FAILS failed"
[ "$FAILS" -eq 0 ]
