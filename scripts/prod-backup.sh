#!/usr/bin/env bash
# Platform backups on the production host (prod-to-vps design D6).
# Installed by scripts/prod-host-setup.sh as /usr/local/lib/agents/backup.sh
# and run as the `agents` user by systemd timers:
#
#   backup.sh daily   agents-backup.timer (daily): local backup kept in
#                     /var/backups/agents (14 copies of agents-*.db and
#                     workspaces-*.tar.gz, as before), then an off-site copy of
#                     the workspaces WITHOUT runs/ (age-encrypted tar) to
#                     R2 workspaces/<UTC stamp>.tar.gz.age
#   backup.sh db      agents-backup-db.timer (every 15 min): consistent
#                     SQLite snapshot, gzip-compressed (keeps 7 days of
#                     15-minute copies inside R2's free tier) then
#                     age-encrypted, to R2 db/<UTC stamp>.db.gz.age
#
# Off-site uploads need both:
#   /etc/agents/r2.env          (0600 agents) R2_ACCOUNT_ID, R2_ACCESS_KEY_ID,
#                               R2_SECRET_ACCESS_KEY, optional R2_BUCKET
#                               (default agents-prod-backup)
#   /etc/agents/backup-age.pub  age recipient(s) (public key; the private key
#                               is kept off the host)
# When either is missing the upload is skipped with a log line; nothing is
# ever uploaded unencrypted. Retention on R2 is the bucket's lifecycle rules.
set -euo pipefail

DATA=/var/lib/agents/data
DB="$DATA/agents.db"
OUT=/var/backups/agents
R2_ENV=/etc/agents/r2.env
AGE_RECIPIENTS=/etc/agents/backup-age.pub
STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
umask 077

log() { printf '[agents-backup] %s\n' "$*"; }

# Loads the R2 settings; returns 1 (after logging why) when off-site upload
# is not configured.
offsite_ready() {
  if [ ! -r "$R2_ENV" ]; then
    log "off-site upload skipped: $R2_ENV missing or unreadable"
    return 1
  fi
  if [ ! -s "$AGE_RECIPIENTS" ]; then
    log "off-site upload skipped: $AGE_RECIPIENTS missing (never uploading unencrypted data)"
    return 1
  fi
  set -a
  # shellcheck disable=SC1090
  . "$R2_ENV"
  set +a
  local v
  for v in R2_ACCOUNT_ID R2_ACCESS_KEY_ID R2_SECRET_ACCESS_KEY; do
    if [ -z "${!v:-}" ]; then
      log "off-site upload skipped: $v not set in $R2_ENV"
      return 1
    fi
  done
  R2_BUCKET="${R2_BUCKET:-agents-prod-backup}"
  # rclone remote `r2` defined through the environment only (no config file
  # holding the credentials). The token is scoped to one bucket, so the
  # bucket existence check is disabled.
  export RCLONE_CONFIG_R2_TYPE=s3
  export RCLONE_CONFIG_R2_PROVIDER=Cloudflare
  export RCLONE_CONFIG_R2_ACCESS_KEY_ID="$R2_ACCESS_KEY_ID"
  export RCLONE_CONFIG_R2_SECRET_ACCESS_KEY="$R2_SECRET_ACCESS_KEY"
  export RCLONE_CONFIG_R2_ENDPOINT="https://${R2_ACCOUNT_ID}.r2.cloudflarestorage.com"
  export RCLONE_CONFIG_R2_NO_CHECK_BUCKET=true
  # rclone 1.60 (Ubuntu) re-reads an upload with HEAD ?versionId=..., which
  # R2 answers 501 Not Implemented; the PUT's ETag (MD5) already verifies it.
  export RCLONE_CONFIG_R2_NO_HEAD=true
  return 0
}

upload() { # <local file> <object key>
  rclone --quiet copyto "$1" "r2:${R2_BUCKET}/$2"
  log "uploaded $2 ($(stat -c %s "$1") bytes, encrypted)"
}

workdir() {
  # Private scratch space next to the data (0700 agents), never /tmp.
  mktemp -d /var/lib/agents/backup-tmp.XXXXXX
}

backup_db() {
  if [ ! -f "$DB" ]; then log "no database yet ($DB): nothing to back up"; return 0; fi
  offsite_ready || return 0
  local tmp
  tmp="$(workdir)"
  # shellcheck disable=SC2064
  trap "rm -rf '$tmp'" EXIT
  sqlite3 "$DB" ".backup '$tmp/agents.db'"
  # Compress before encrypting: ciphertext does not compress.
  gzip -c "$tmp/agents.db" | age -R "$AGE_RECIPIENTS" -o "$tmp/agents.db.gz.age"
  rm -f "$tmp/agents.db"
  upload "$tmp/agents.db.gz.age" "db/$STAMP.db.gz.age"
}

backup_daily() {
  if [ ! -f "$DB" ]; then log "no database yet ($DB): nothing to back up"; return 0; fi
  # Local backup (unchanged behaviour): DB + all of data_dir, keep 14.
  sqlite3 "$DB" ".backup '$OUT/agents-$STAMP.db'"
  tar -C "$DATA" --exclude=agents.db --exclude='agents.db-*' -czf "$OUT/workspaces-$STAMP.tar.gz" .
  # shellcheck disable=SC2012
  ls -1t "$OUT"/agents-*.db 2>/dev/null | tail -n +15 | xargs -r rm -f
  # shellcheck disable=SC2012
  ls -1t "$OUT"/workspaces-*.tar.gz 2>/dev/null | tail -n +15 | xargs -r rm -f
  log "local backup $STAMP done"

  # Off-site: workspaces without runs/ (run traces never leave the host).
  offsite_ready || return 0
  local tmp
  tmp="$(workdir)"
  # shellcheck disable=SC2064
  trap "rm -rf '$tmp'" EXIT
  tar -C "$DATA" --anchored --exclude=./agents.db --exclude='./agents.db-*' --exclude=./runs \
    -czf - . | age -R "$AGE_RECIPIENTS" -o "$tmp/workspaces.tar.gz.age"
  upload "$tmp/workspaces.tar.gz.age" "workspaces/$STAMP.tar.gz.age"
}

case "${1:-}" in
  daily) backup_daily ;;
  db) backup_db ;;
  *) echo "usage: $0 daily|db" >&2; exit 2 ;;
esac
