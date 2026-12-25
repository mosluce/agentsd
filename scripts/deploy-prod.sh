#!/usr/bin/env bash
# Deploy a release of agentsd to the production host (prod-to-vps
# design D3/D4). Runs on the operator's machine (macOS or Linux) and drives
# the host over SSH; the host-side steps are scripts/deploy-prod-remote.sh.
#
# Usage:
#   scripts/deploy-prod.sh <sha>                deploy a commit on main
#   scripts/deploy-prod.sh --with-ingress <sha> also restart agents-ingress
#                                               on the new release once it
#                                               is healthy (ingress code,
#                                               [ingress]/[line]/[shared_bot]
#                                               config or channel secrets
#                                               changed; docs/deployment.md)
#   scripts/deploy-prod.sh --stage-only <sha>   download, install, build the
#                                               tool image and preflight;
#                                               change nothing that runs. A
#                                               later deploy of the same sha
#                                               skips the upload and build
#   scripts/deploy-prod.sh [--max-wait <min>] <sha>
#                                               wait at most <min> minutes
#                                               (default 15, 0 = check once)
#                                               for an idle worker
#   scripts/deploy-prod.sh --no-start <sha>     install + preflight + switch
#                                               the release, do not start
#                                               (agentsd must be stopped;
#                                               used before the cutover)
#   scripts/deploy-prod.sh --first-start <sha>  first start on a new host
#                                               (cutover, old host stopped):
#                                               starts agentsd,
#                                               agents-ingress and (if not
#                                               yet running) cloudflared,
#                                               enables them once healthy;
#                                               if not, stops and disables
#                                               agentsd and agents-ingress
#                                               (the new host has its own
#                                               tunnel and domain, so
#                                               cloudflared stays up)
#   scripts/deploy-prod.sh --rollback [<sha>] [--restore-db] [--force-schema]
#                                               switch back to a kept release
#                                               (default: the one deployed
#                                               before the current one).
#                                               Refused when the DB is newer
#                                               than the target's recorded
#                                               version, unless --restore-db
#                                               and the target is the previous
#                                               release; --force-schema skips
#                                               the check when a version is
#                                               not recorded. agents-ingress
#                                               is restarted on the target
#   scripts/deploy-prod.sh --status             current SHA and kept releases
#
# Env (PROD_HOST and PUBLIC_URL may also be set in the operator's config file,
# ${XDG_CONFIG_HOME:-~/.config}/agentsd/deploy.env, a shell file outside the
# repository; the environment wins):
#   PROD_HOST       SSH destination (required; the user comes from
#                   ~/.ssh/config, normally `deploy`)
#   PUBLIC_URL      public base URL for the health check (required; set it to
#                   the empty string to skip the public check)
#   DEPLOY_ENV      another path for the config file
#   HEALTH_TIMEOUT  seconds to wait for a healthy start (default 90)
#   HEALTH_MIN_UP   seconds the new process must stay up (default 30)
#
# Deploy steps (design D4): the SHA must be an ancestor of origin/main; the
# artifact agentsd-<sha> of a successful workflow_dispatch run of main's
# release workflow (.github/workflows/release.yml) is downloaded with gh and
# its sha256 checked here and on the host; it is installed in /opt/agents/releases/<sha>/. The tool image is
# rebuilt (agents-tools:<sha12>, tagged agents-tools:dev) only when
# images/tools differs from the deployed one. The new binary runs
# `agentsd preflight` on a snapshot of the DB (deleted afterwards), then
# serves the console from it on 127.0.0.1:8082 (expects 200). The tool image
# agents-tools:dev is pointed at the new image only for the preflight and
# again at the switch. Then it waits until the worker is idle (no running
# run, no claimed inbound event; crash leftovers older than run_timeout_secs
# + 60 s ignored) for at most --max-wait minutes, else it exits 3. Any
# failure up to here leaves production untouched. Then: stop agentsd,
# pre-deploy-<sha>.db backup, switch /opt/agents/current, start, health check
# (active, no restarts, local and public /console/login 200). On failure it rolls
# back automatically, restoring the previous binary AND pre-deploy-<sha>.db
# (writes after the switch are discarded), and exits 1. agents-ingress ([ingress] mode = "external") keeps receiving
# into the DB while agentsd is stopped; it is stopped only for a DB restore
# and started again with agentsd. On success it records /usr/local/bin/agentsd.sha and keeps 5
# releases (plus the previous one) and 5 pre-deploy backups. From the stop
# on, Ctrl-C/TERM/HUP are ignored, and an unexpected failure (e.g. SSH)
# tries to bring the previous release back up before exiting.
#
# Remote command strings are built on purpose on this side (SHAs are
# validated hex; other arguments go through printf %q).
# shellcheck disable=SC2029
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$SCRIPT_DIR/.." && pwd)"
REMOTE_HELPER="$SCRIPT_DIR/deploy-prod-remote.sh"
HEALTH_TIMEOUT="${HEALTH_TIMEOUT:-90}"
HEALTH_MIN_UP="${HEALTH_MIN_UP:-30}"
WORKFLOW=release.yml

# Logging never fails: after a hangup the terminal is gone and the switch
# phase must still finish.
log() { printf '[deploy-prod] %s\n' "$*" >&2 || true; }
die() { printf '[deploy-prod] ERROR: %s\n' "$*" >&2 || true; exit 1; }
usage() { awk '/^# Usage:/{p=1} /^# Deploy steps/{exit} p' "$0" | sed 's/^# \{0,1\}//'; }

# ---------------------------------------------------------------- arguments
MODE=deploy
SHA_ARG=""
NO_START=0
FIRST_START=0
WITH_INGRESS=0
STAGE_ONLY=0
MAX_WAIT=15
RESTORE_DB=0
FORCE_SCHEMA=0
while [ $# -gt 0 ]; do
  case "$1" in
    -h|--help) usage; exit 0 ;;
    --status) MODE=status ;;
    --rollback) MODE=rollback ;;
    --no-start) NO_START=1 ;;
    --first-start) FIRST_START=1 ;;
    --with-ingress) WITH_INGRESS=1 ;;
    --stage-only) STAGE_ONLY=1 ;;
    --max-wait)
      [ $# -ge 2 ] || die "--max-wait needs a number of minutes"
      MAX_WAIT="$2"; shift ;;
    --restore-db) RESTORE_DB=1 ;;
    --force-schema) FORCE_SCHEMA=1 ;;
    -*) die "unknown option: $1 (see --help)" ;;
    *)
      [ -z "$SHA_ARG" ] || die "only one <sha> may be given"
      SHA_ARG="$1" ;;
  esac
  shift
done

if [ -n "$SHA_ARG" ] && ! [[ "$SHA_ARG" =~ ^[0-9a-f]{7,40}$ ]]; then
  die "<sha> must be 7-40 lowercase hex characters: $SHA_ARG"
fi
case "$MODE" in
  deploy)
    [ -n "$SHA_ARG" ] || die "missing <sha> (see --help)"
    [ "$RESTORE_DB" = 0 ] || die "--restore-db is only valid with --rollback"
    [ "$FORCE_SCHEMA" = 0 ] || die "--force-schema is only valid with --rollback"
    [ $((NO_START + FIRST_START)) -le 1 ] || die "--no-start and --first-start are mutually exclusive"
    [ $((NO_START + WITH_INGRESS)) -le 1 ] || die "--with-ingress starts nothing with --no-start"
    [ $((STAGE_ONLY + NO_START + FIRST_START + WITH_INGRESS)) -le 1 ] || [ "$STAGE_ONLY" = 0 ] \
      || die "--stage-only takes no other mode option"
    [[ "$MAX_WAIT" =~ ^[0-9]+$ ]] || die "--max-wait must be a number of minutes"
    ;;
  rollback)
    [ $((NO_START + FIRST_START + WITH_INGRESS + STAGE_ONLY)) = 0 ] || die "--no-start/--first-start/--with-ingress are not valid with --rollback (it always restarts agents-ingress; no --stage-only)"
    ;;
  status)
    [ -z "$SHA_ARG" ] && [ $((NO_START + FIRST_START + WITH_INGRESS + STAGE_ONLY + RESTORE_DB + FORCE_SCHEMA)) = 0 ] \
      || die "--status takes no other arguments"
    ;;
esac
[[ "$HEALTH_TIMEOUT" =~ ^[0-9]+$ ]] && [[ "$HEALTH_MIN_UP" =~ ^[0-9]+$ ]] \
  || die "HEALTH_TIMEOUT and HEALTH_MIN_UP must be integers"

# The production host is not in the repository: environment, then config file.
DEPLOY_ENV="${DEPLOY_ENV:-${XDG_CONFIG_HOME:-$HOME/.config}/agentsd/deploy.env}"
env_host="${PROD_HOST-}"
env_url_set="${PUBLIC_URL+1}"
env_url="${PUBLIC_URL-}"
if [ -f "$DEPLOY_ENV" ]; then
  # shellcheck disable=SC1090
  . "$DEPLOY_ENV"
fi
if [ -n "$env_host" ]; then PROD_HOST="$env_host"; fi
if [ -n "$env_url_set" ]; then PUBLIC_URL="$env_url"; fi
[ -n "${PROD_HOST:-}" ] || die "PROD_HOST is not set (environment or $DEPLOY_ENV)"
[ -n "${PUBLIC_URL+1}" ] || die "PUBLIC_URL is not set (environment or $DEPLOY_ENV; empty skips the public check)"
PUBLIC_URL="${PUBLIC_URL%/}"

need() { command -v "$1" >/dev/null 2>&1 || die "$1 is required but not installed"; }
need ssh
[ -f "$REMOTE_HELPER" ] || die "missing $REMOTE_HELPER"

# ------------------------------------------------------------- ssh plumbing
TMP="$(mktemp -d /tmp/deploy-prod.XXXXXX)"
SSH_OPTS=(-o BatchMode=yes -o ServerAliveInterval=30 -o ServerAliveCountMax=6
  -o ControlMaster=auto -o "ControlPath=$TMP/cm" -o ControlPersist=300)

quote_args() {
  local a out=""
  for a in "$@"; do out="$out $(printf '%q' "$a")"; done
  printf '%s' "$out"
}

# rh <command> [args...]: run a host-side step (as root via sudo -n).
rh() {
  ssh "${SSH_OPTS[@]}" "$PROD_HOST" "sudo -n bash -s --$(quote_args "$@")" < "$REMOTE_HELPER"
}

# kv <key> <text>: value of `key=` in key=value output.
kv() { printf '%s\n' "$2" | sed -n "s/^$1=//p" | head -n 1; }

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

# PHASE drives the cleanup when the script dies unexpectedly.
PHASE=init
CUR=""
DEV_IMAGE=""
REC_TREE=""
TOOLS_RETAGGED=0
SHA=""
TARGET=""
VER_BEFORE=""

# enter_switch: from here on production is being changed. Signals are
# ignored (children inherit that, so ssh keeps running too) so a Ctrl-C or a
# closed terminal cannot leave agentsd stopped half-way.
enter_switch() {
  PHASE=switch
  trap '' INT TERM HUP
}

# recover_switch: best effort after an unexpected exit in the switch phase
# (an SSH step failed). Brings a consistent release back up, or says why not.
# shellcheck disable=SC2329  # invoked from on_exit
recover_switch() {
  local st now active ver
  if ! st="$(rh state)"; then
    log "!!! cannot reach $PROD_HOST to recover; the host state is uncertain."
    log "!!! check with: $0 --status   (and $0 --rollback if needed)"
    return
  fi
  now="$(kv current "$st")"
  active="$(kv active "$st")"
  ver="$(kv db_version "$st")"
  if [ "$MODE" = deploy ] && [ "$FIRST_START" = 1 ]; then
    # Never leave a half-started bot connection behind (same bot tokens as
    # the old host; design D7).
    log "!!! first start interrupted: stopping and disabling agentsd and agents-ingress on $PROD_HOST"
    log "!!! re-run $0 --first-start $SHA when ready"
    rh first-abort >/dev/null
    return
  fi
  if [ "$active" = active ]; then
    log "!!! agentsd is running ${now:-?}; verify with: $0 --status"
    return
  fi
  if [ "$MODE" = rollback ]; then
    # Both ends of a rollback match the DB at every step: the target passed
    # the schema check, and the release rolled back from migrates forward.
    log "!!! rollback interrupted: starting ${now:-?} (current) again"
  elif [ -n "$CUR" ] && [ "$now" = "$CUR" ]; then
    log "!!! deploy interrupted: starting $CUR (still current) again"
  elif [ -n "$CUR" ] && [ "$now" = "$SHA" ] && [ -n "$VER_BEFORE" ] && [ "$ver" = "$VER_BEFORE" ]; then
    log "!!! deploy interrupted after the switch (DB version unchanged): switching back to $CUR"
    rh switch "$CUR" >/dev/null || { log "!!! switch back failed; check $0 --status"; return; }
    now="$CUR"
  else
    log "!!! deploy interrupted: current=${now:-<none>} DB version=${ver:-?} (before: ${VER_BEFORE:-?})."
    log "!!! not starting anything automatically; check $0 --status and use $0 --rollback"
    return
  fi
  [ -n "$now" ] || return
  rh tools-use "$now" >/dev/null
  if rh start >/dev/null; then
    log "!!! agentsd started on ${now}; run $0 --status and check the console"
  else
    log "!!! starting agentsd failed; investigate on the host (journalctl -u agentsd)"
  fi
}

# shellcheck disable=SC2329  # invoked by the EXIT trap
on_exit() {
  local rc=$?
  set +e
  if [ "$rc" != 0 ]; then
    case "$PHASE" in
      tools|preflight|waiting)
        [ "$PHASE" = preflight ] && rh preflight-cleanup "$SHA" >/dev/null 2>&1
        if [ "$TOOLS_RETAGGED" = 1 ]; then
          log "restoring the previous agents-tools:dev"
          if [ -n "$CUR" ]; then
            rh tools-use "$CUR" >/dev/null
          else
            rh tools-restore "$DEV_IMAGE" "$REC_TREE" >/dev/null
          fi
        fi
        log "deploy aborted before the switch: the running version is unchanged"
        ;;
      switch)
        log "!!! interrupted while changing production (exit $rc); trying to recover"
        recover_switch
        ;;
    esac
  fi
  ssh "${SSH_OPTS[@]}" -O exit "$PROD_HOST" >/dev/null 2>&1
  rm -rf "$TMP"
  exit "$rc"
}
trap on_exit EXIT
trap 'exit 130' INT TERM HUP

# ------------------------------------------------------------- health check
# health_check <NRestarts baseline>
health_check() {
  local base="$1" start=$SECONDS out active nr http ing pub el
  while :; do
    out="$(rh health 2>/dev/null)" || out=""
    active="$(kv active "$out")"
    nr="$(kv nrestarts "$out")"
    http="$(kv http "$out")"
    ing="$(kv ingress "$out")"
    pub=skip
    if [ -n "$PUBLIC_URL" ]; then
      pub="$(curl -s -o /dev/null -m 10 -w '%{http_code}' "$PUBLIC_URL/console/login" 2>/dev/null || true)"
    fi
    el=$((SECONDS - start))
    log "health +${el}s: agentsd=${active:-?} NRestarts=${nr:-?} local=/console/login ${http:-?} public=/console/login ${pub:-?} (ingress=${ing:-?})"
    if [ -n "$nr" ] && [ "$nr" != "$base" ]; then log "agentsd restarted"; return 1; fi
    case "$active" in failed|inactive) log "agentsd is $active"; return 1 ;; esac
    if [ "$active" = active ] && [ "$http" = 200 ] \
      && { [ "$pub" = skip ] || [ "$pub" = 200 ]; } && [ "$el" -ge "$HEALTH_MIN_UP" ]; then
      return 0
    fi
    if [ "$el" -ge "$HEALTH_TIMEOUT" ]; then log "not healthy within ${HEALTH_TIMEOUT}s"; return 1; fi
    sleep 5
  done
}

# start_and_check [--first]: start agentsd and run the health check.
start_and_check() {
  local out base
  out="$(rh start "$@")"
  base="$(kv nrestarts "$out")"
  health_check "$base"
}

# restart_ingress: move agents-ingress to the current release. A failure is
# reported, not rolled back: the worker is healthy and the ingress keeps
# retrying (Restart=always); inbound events wait in the DB meanwhile.
restart_ingress() {
  local out st
  out="$(rh ingress restart)" || out=""
  st="$(kv ingress "$out")"
  if [ "$st" = active ] || [ "$st" = inactive ]; then
    log "agents-ingress: ${st}"
  else
    log "WARNING: agents-ingress is ${st:-unknown} after the restart; recent log:"
    rh journal 30 agents-ingress || true
  fi
}

# ------------------------------------------------------------------- status
if [ "$MODE" = status ]; then
  rh status
  exit 0
fi

# ----------------------------------------------------------------- rollback
if [ "$MODE" = rollback ]; then
  STATE="$(rh state)"
  CUR="$(kv current "$STATE")"
  PREV="$(kv previous "$STATE")"
  [ -n "$CUR" ] || die "no release is current on $PROD_HOST"
  if [ -n "$SHA_ARG" ]; then
    need git
    TARGET="$(git -C "$REPO" rev-parse --verify --quiet "$SHA_ARG^{commit}" 2>/dev/null || true)"
    [ -n "$TARGET" ] || { [ ${#SHA_ARG} = 40 ] && TARGET="$SHA_ARG"; } \
      || die "cannot resolve $SHA_ARG locally; pass the full 40-character SHA (see --status)"
  else
    TARGET="$PREV"
    [ -n "$TARGET" ] || die "no previous release recorded for $CUR; pass a <sha> from --status"
  fi
  [ "$TARGET" != "$CUR" ] || die "$TARGET is already current"
  TSTATE="$(rh state "$TARGET")"
  [ -n "$(kv release_hash "$TSTATE")" ] || die "release $TARGET is not kept on the host (see --status)"

  # The target's migrator refuses a DB with migrations it does not know, so
  # the DB must not be newer than the version the target last ran with.
  VER_NOW="$(kv db_version "$STATE")"
  TGT_VER="$(kv release_db_version "$TSTATE")"
  PRE_VER="$(kv current_predeploy_version "$STATE")"
  RESTORE=0
  if [ -z "$TGT_VER" ]; then
    [ "$FORCE_SCHEMA" = 1 ] || die "no DB version recorded for $TARGET (it never started healthy here); its schema compatibility is unknown. Re-run with --force-schema to roll back anyway (the database is left as is)"
    log "WARNING: --force-schema: DB version of $TARGET unknown; the database (version $VER_NOW) is left as is"
  elif [ "$VER_NOW" -gt "$TGT_VER" ]; then
    [ "$TARGET" = "$PREV" ] || die "the DB (version $VER_NOW) is newer than $TARGET ran with ($TGT_VER); only the previous release ($PREV) can be restored to, one release at a time"
    if [ -z "$PRE_VER" ]; then
      die "no pre-deploy record for $CUR: cannot restore a DB that $TARGET (version $TGT_VER) can open"
    fi
    [ "$PRE_VER" -le "$TGT_VER" ] || die "pre-deploy-$CUR.db has version $PRE_VER, newer than $TARGET ran with ($TGT_VER); restoring it would not help"
    if [ "$RESTORE_DB" != 1 ]; then
      die "$CUR applied migrations ($PRE_VER -> $VER_NOW): rolling back restores pre-deploy-$CUR.db and DISCARDS every write since that deploy (the live DB is kept as pre-restore-*.db). Re-run with --restore-db to accept."
    fi
    RESTORE=1
  elif [ "$RESTORE_DB" = 1 ]; then
    log "the DB (version $VER_NOW) already fits $TARGET ($TGT_VER): --restore-db ignored, the database is left as is"
  fi

  log "rolling back $PROD_HOST: $CUR -> $TARGET"
  enter_switch
  rh stop
  if [ "$RESTORE" = 1 ]; then rh restore-db "$CUR"; fi
  rh switch "$TARGET"
  rh tools-use "$TARGET"
  if start_and_check; then
    rh record "$TARGET" --started
    restart_ingress
    PHASE=finished
    log "rolled back to $TARGET$([ "$RESTORE" = 1 ] && echo ' (database restored; writes since the deploy of '"$CUR"' discarded)')"
    exit 0
  fi
  rh journal 40
  PHASE=finished
  die "rolled back to $TARGET but it is not healthy; investigate on the host (journalctl -u agentsd)"
fi

# ------------------------------------------------------------------- deploy
need git
need gh
need curl
command -v sha256sum >/dev/null 2>&1 || need shasum

log "fetching origin/main"
git -C "$REPO" fetch --quiet origin main
SHA="$(git -C "$REPO" rev-parse --verify --quiet "$SHA_ARG^{commit}" 2>/dev/null || true)"
[ -n "$SHA" ] || die "unknown commit $SHA_ARG (after fetching origin/main)"
git -C "$REPO" merge-base --is-ancestor "$SHA" origin/main \
  || die "$SHA is not an ancestor of origin/main; prod only runs commits on main"
log "deploying $SHA to $PROD_HOST"

STATE="$(rh state "$SHA")"
CUR="$(kv current "$STATE")"
ACTIVE="$(kv active "$STATE")"
STARTED_BEFORE="$(kv started_before "$STATE")"
RELEASE_HASH="$(kv release_hash "$STATE")"
REC_TREE="$(kv recorded_tools_tree "$STATE")"
RELEASE_IMAGE="$(kv release_image "$STATE")"
DEV_IMAGE="$(kv dev_image "$STATE")"
log "host: current=${CUR:-<none>} agentsd=${ACTIVE:-?}"

if [ "$CUR" = "$SHA" ] && [ "$ACTIVE" = active ] && [ "$STAGE_ONLY" = 0 ]; then
  log "$SHA is already current and running; nothing to deploy"
  if [ "$WITH_INGRESS" = 1 ]; then restart_ingress; fi
  PHASE=finished
  exit 0
fi
if [ "$NO_START" = 1 ] && [ "$ACTIVE" = active ]; then
  die "--no-start needs agentsd stopped (it is running $CUR)"
fi
if [ "$STARTED_BEFORE" = 1 ] && [ "$FIRST_START" = 1 ]; then
  die "agentsd has been started on this host before; omit --first-start"
fi
if [ "$STARTED_BEFORE" != 1 ] && [ "$NO_START" = 0 ] && [ "$FIRST_START" = 0 ] && [ "$STAGE_ONLY" = 0 ]; then
  die "agentsd has never been started on this host: use --no-start (before the cutover) or --first-start (at the cutover, after the old host is stopped)"
fi

# 1. Artifact.
log "looking up artifact agentsd-$SHA"
# Only artifacts from runs on main: a run started from another branch uses
# that branch's copy of release.yml, which may skip the checks.
RUN_ID="$(cd "$REPO" && gh api "repos/{owner}/{repo}/actions/artifacts?name=agentsd-$SHA&per_page=30" \
  --jq '[.artifacts[] | select(.expired == false and .workflow_run.head_branch == "main")] | sort_by(.created_at) | last | .workflow_run.id // empty')" \
  || die "gh api failed (is gh authenticated? gh auth status)"
if [ -z "$RUN_ID" ]; then
  log "no unexpired artifact agentsd-$SHA. Build it first:"
  log "  gh workflow run $WORKFLOW --ref main -f sha=$SHA"
  log "  gh run watch \$(gh run list --workflow $WORKFLOW --limit 1 --json databaseId --jq '.[0].databaseId')"
  PHASE=finished
  exit 1
fi
RUN_INFO="$(cd "$REPO" && gh api "repos/{owner}/{repo}/actions/runs/$RUN_ID" \
  --jq '[.path, .event, (.conclusion // "none"), (.head_branch // "none")] | join(" ")')" \
  || die "gh api failed reading run $RUN_ID"
read -r RUN_PATH RUN_EVENT RUN_CONCL RUN_BRANCH <<<"$RUN_INFO"
case "$RUN_PATH" in
  ".github/workflows/$WORKFLOW"|".github/workflows/$WORKFLOW@refs/heads/main") ;;
  *) die "run $RUN_ID is not the release workflow ($RUN_PATH)" ;;
esac
[ "$RUN_EVENT" = workflow_dispatch ] || die "run $RUN_ID was triggered by '$RUN_EVENT', not workflow_dispatch"
[ "$RUN_CONCL" = success ] || die "run $RUN_ID did not succeed (conclusion '$RUN_CONCL')"
[ "$RUN_BRANCH" = main ] || die "run $RUN_ID ran on '$RUN_BRANCH', not main"
ART="$TMP/artifact"
log "downloading artifact from run $RUN_ID ($RUN_PATH on main, $RUN_EVENT, $RUN_CONCL)"
(cd "$REPO" && gh run download "$RUN_ID" -n "agentsd-$SHA" -D "$ART") >/dev/null
for f in agentsd agentsd.sha256 SOURCE_SHA tools-tree; do
  [ -s "$ART/$f" ] || die "artifact is missing $f"
done
[ "$(tr -d '[:space:]' < "$ART/SOURCE_SHA")" = "$SHA" ] || die "artifact SOURCE_SHA does not match $SHA"
HASH="$(sha256_of "$ART/agentsd")"
[ "$HASH" = "$(cut -d' ' -f1 < "$ART/agentsd.sha256")" ] || die "sha256 mismatch for the downloaded agentsd"
TREE="$(tr -d '[:space:]' < "$ART/tools-tree")"
[ "$TREE" = "$(git -C "$REPO" rev-parse "$SHA:images/tools")" ] || die "artifact tools-tree does not match $SHA:images/tools"
log "artifact verified: sha256 $HASH"

# 2. Upload and verify on the host.
if [ "$RELEASE_HASH" = "$HASH" ]; then
  log "release already on the host with the same sha256"
else
  log "uploading to $PROD_HOST:/opt/agents/releases/$SHA/"
  rh incoming "$SHA"
  for f in agentsd agentsd.sha256 SOURCE_SHA tools-tree; do
    ssh "${SSH_OPTS[@]}" "$PROD_HOST" \
      "sudo -n tee /opt/agents/releases/.incoming-$SHA/$f >/dev/null" < "$ART/$f"
  done
  rh install "$SHA" "$HASH"
fi

# 3. Tool image.
PHASE=tools
if [ -n "$DEV_IMAGE" ] && [ "$REC_TREE" = "$TREE" ]; then
  rh tools-adopt "$SHA"
elif [ -n "$RELEASE_IMAGE" ]; then
  log "tool image agents-tools:${SHA:0:12} already built on the host"
  TOOLS_RETAGGED=1
  rh tools-built "$SHA"
else
  log "building tool image agents-tools:${SHA:0:12} on the host (images/tools changed: ${REC_TREE:-none} -> $TREE)"
  git -C "$REPO" archive --format=tar "$SHA:images/tools" \
    | ssh "${SSH_OPTS[@]}" "$PROD_HOST" "sudo -n docker build -q -t agents-tools:${SHA:0:12} -" >/dev/null  # build context: the images/tools tree of $SHA
  TOOLS_RETAGGED=1
  rh tools-built "$SHA"
fi

# 4. Preflight on a DB snapshot.
PHASE=preflight
rh preflight "$SHA" || die "preflight failed"
# Until the switch, the running release keeps its own tool image (the wait
# below can take minutes).
if [ "$TOOLS_RETAGGED" = 1 ]; then
  if [ -n "$CUR" ]; then rh tools-use "$CUR" >/dev/null; else rh tools-restore "$DEV_IMAGE" "$REC_TREE" >/dev/null; fi
  TOOLS_RETAGGED=0
fi
if [ "$STAGE_ONLY" = 1 ]; then
  PHASE=finished
  log "staged $SHA (installed, tool image ready, preflight passed); nothing that runs was changed"
  log "deploy it with: $0 $SHA"
  exit 0
fi

# 5. Wait for an idle worker (prod-deployment: 等 worker 閒置才重啟).
if [ "$NO_START" = 0 ] && [ "$ACTIVE" = active ]; then
  PHASE=waiting
  if ! rh wait-idle $((MAX_WAIT * 60)) >/dev/null; then
    PHASE=finished
    log "the worker was not idle within $MAX_WAIT min; nothing was changed ($SHA stays installed: re-run, or raise --max-wait)"
    exit 3
  fi
fi

# 6. Switch.
enter_switch
if [ "$NO_START" = 1 ]; then
  rh backup "$SHA" >/dev/null
  if [ "$CUR" != "$SHA" ]; then rh switch "$SHA" --record-previous; fi
  rh tools-use "$SHA" >/dev/null
  rh record "$SHA"
  rh prune
  PHASE=finished
  log "installed $SHA (preflight passed); agentsd NOT started (--no-start)"
  exit 0
fi

rh stop
if ! BACKUP_OUT="$(rh backup "$SHA")"; then
  if [ -n "$CUR" ] && [ "$ACTIVE" = active ]; then
    log "pre-deploy backup failed: starting $CUR again"
    rh start >/dev/null || true
  fi
  PHASE=finished
  die "pre-deploy backup failed; release not switched (check --status)"
fi
VER_BEFORE="$(kv db_version "$BACKUP_OUT")"
HAD_DB="$(kv has_db "$STATE")"
if [ "$CUR" != "$SHA" ]; then rh switch "$SHA" --record-previous; fi
rh tools-use "$SHA" >/dev/null
FIRST_FLAG=""
ENABLE_FLAG=""
if [ "$FIRST_START" = 1 ]; then FIRST_FLAG=--first; ENABLE_FLAG=--enable; fi
# shellcheck disable=SC2086
if start_and_check $FIRST_FLAG; then
  rh record "$SHA" --started $ENABLE_FLAG
  if [ "$WITH_INGRESS" = 1 ] && [ "$FIRST_START" = 0 ]; then restart_ingress; fi
  rh prune
  PHASE=finished
  log "deployed $SHA to $PROD_HOST"
  exit 0
fi

# 7. Automatic rollback.
log "deploy of $SHA failed the health check; recent agentsd log:"
rh journal 40
if [ "$FIRST_START" = 1 ]; then
  rh first-abort
  PHASE=finished
  die "first start of $SHA failed: agentsd and agents-ingress stopped and disabled on $PROD_HOST (cloudflared left running)"
fi
if [ -z "$CUR" ] || [ "$CUR" = "$SHA" ]; then
  rh stop
  PHASE=finished
  die "no previous release to roll back to: agentsd stopped"
fi
log "rolling back to $CUR"
rh stop
# prod-deployment: a failed deploy restores the binary AND the database
# (the pre-deploy backup was taken after the stop, so only writes made
# while the new release ran are discarded, including inbound events saved
# meanwhile by agents-ingress).
RESTORED=0
if [ "$HAD_DB" = 1 ]; then
  log "restoring pre-deploy-$SHA.db"
  rh restore-db "$SHA"
  RESTORED=1
fi
rh switch "$CUR"
rh tools-use "$CUR"
if start_and_check; then
  rh record "$CUR" --started
  PHASE=finished
  if [ "$RESTORED" = 1 ]; then
    die "deploy of $SHA FAILED; rolled back to $CUR and restored the pre-deploy database (writes after the switch were discarded)"
  fi
  die "deploy of $SHA FAILED; rolled back to $CUR (database unchanged)"
fi
rh journal 40
PHASE=finished
die "deploy of $SHA FAILED and the rollback to $CUR is not healthy either; investigate on the host now"
