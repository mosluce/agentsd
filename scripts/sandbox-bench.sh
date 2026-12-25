#!/usr/bin/env bash
# Compare tool-sandbox costs under runc and runsc (gvisor-sandbox task 2.5).
#
# Runs on a Linux host with Docker, both runtimes registered and the tool
# image present (on macOS: re-runs itself in the Lima VM, like
# scripts/gvisor-install.sh). Containers get the platform's hardening (see
# crates/sandbox/src/spec.rs): read-only rootfs, tmpfs /tmp, cap-drop ALL,
# no-new-privileges, init, no network, the caller's uid:gid, a bind-mounted
# workspace, 1 CPU / 1 GiB / 512 pids.
#
# Measured per runtime, median of N (default 5) runs, in milliseconds:
#   start      `docker run -d` until a first `docker exec true` returned
#   exec       one `docker exec true` in a running container
#   files-ws   create 2000 small files in /workspace (bind mount)
#   files-tmp  create 2000 small files in /tmp (tmpfs)
#   git        git init + add + commit of 2000 files in /workspace
#   rm-ws      rm -rf of those 2000 files in /workspace
#
# Usage: scripts/sandbox-bench.sh [runs]
# Env:   TOOL_IMAGE (default agents-tools:dev), RUNTIMES (default "runc runsc"),
#        LIMA_VM / LIMACTL (macOS only)
set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
  VM="${LIMA_VM:-agents-linux}"
  LIMACTL="${LIMACTL:-limactl}"
  SCRIPT="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
  exec "$LIMACTL" shell "$VM" -- sg docker -c "bash '$SCRIPT' ${1:-}"
fi

RUNS="${1:-5}"
IMAGE="${TOOL_IMAGE:-agents-tools:dev}"
RUNTIMES="${RUNTIMES:-runc runsc}"
WORK="$(mktemp -d)"
chmod 700 "$WORK"
NAME="agents-bench-$$"
trap 'docker rm -f "$NAME" >/dev/null 2>&1 || true; rm -rf "$WORK"' EXIT

now_ms() { echo $(( $(date +%s%N) / 1000000 )); }

median() { sort -n | awk '{a[NR]=$1} END {print (NR%2 ? a[(NR+1)/2] : int((a[NR/2]+a[NR/2+1])/2))}'; }

run_container() {
  local rt="$1"
  mkdir -p "$WORK/ws"
  docker run -d --name "$NAME" --runtime "$rt" --user "$(id -u):$(id -g)" \
    --read-only --tmpfs /tmp:mode=1777 --cap-drop ALL --security-opt no-new-privileges \
    --init --network none --cpus 1 --memory 1g --memory-swap 1g --pids-limit 2048 \
    -e HOME=/tmp -e USER=agent -e LOGNAME=agent \
    --mount "type=bind,src=$WORK/ws,dst=/workspace" -w /workspace \
    "$IMAGE" sleep infinity >/dev/null
}

timed_exec() {
  local t0 t1
  t0=$(now_ms)
  docker exec "$NAME" sh -c "$1" >/dev/null
  t1=$(now_ms)
  echo $(( t1 - t0 ))
}

# shellcheck disable=SC2016  # expanded inside the container
FILES='i=0; while [ $i -lt 2000 ]; do echo "line $i" > "$D/f$i.txt"; i=$((i+1)); done'
GIT='cd /workspace/repo && git init -q && git -c user.name=b -c user.email=b@x add -A && git -c user.name=b -c user.email=b@x commit -qm bench'

printf '| runtime | start | exec | files-ws | files-tmp | git | rm-ws |\n'
printf '|---|---:|---:|---:|---:|---:|---:|\n'
for rt in $RUNTIMES; do
  declare -A samples=()
  for _ in $(seq 1 "$RUNS"); do
    rm -rf "$WORK/ws"
    t0=$(now_ms)
    run_container "$rt"
    docker exec "$NAME" true
    t1=$(now_ms)
    samples[start]+="$(( t1 - t0 )) "
    samples[exec]+="$(timed_exec true) "
    samples[files-ws]+="$(timed_exec "mkdir -p /workspace/repo && D=/workspace/repo; $FILES") "
    samples[files-tmp]+="$(timed_exec "mkdir -p /tmp/d && D=/tmp/d; $FILES") "
    samples[git]+="$(timed_exec "$GIT") "
    samples[rm-ws]+="$(timed_exec 'rm -rf /workspace/repo') "
    docker rm -f "$NAME" >/dev/null
  done
  row="| $rt"
  for k in start exec files-ws files-tmp git rm-ws; do
    row+=" | $(tr ' ' '\n' <<<"${samples[$k]}" | grep . | median)"
  done
  echo "$row |"
  unset samples
done
echo
echo "runs per value: $RUNS (median, ms); $(nproc) CPUs; $(docker version --format 'Docker {{.Server.Version}}'); $(runsc --version 2>/dev/null | head -n1)"
