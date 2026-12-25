#!/usr/bin/env bash
# One-time bootstrap of a fresh production VPS (prod-to-vps design D2).
# Runs as root on the VPS; idempotent (every step is skipped when done).
#
#   ssh root@prod.example.com 'bash -s' < scripts/vps-bootstrap.sh
#   # ... verify the printed checks from a second terminal, then:
#   ssh root@prod.example.com 'bash -s -- --apply-sshd' < scripts/vps-bootstrap.sh
#
# What it does:
#   - user `deploy` (bash, password locked) with passwordless sudo
#     (/etc/sudoers.d/90-deploy, checked with `visudo -c` before install);
#     root's authorized_keys are merged into deploy's (keys already there stay)
#   - purges the preinstalled `monarx-agent` (third-party daemon) with its
#     apt source and signing key
#   - 2 GiB swap file /swapfile (+ /etc/fstab entry)
#   - SSH hardening drop-in /etc/ssh/sshd_config.d/00-hardening.conf
#     (PermitRootLogin no, PasswordAuthentication no,
#     KbdInteractiveAuthentication no). The `00-` prefix sorts it before
#     cloud-init's 50-cloud-init.conf: sshd keeps the first value it reads.
#     Without --apply-sshd the drop-in is only staged as `.pending` (sshd
#     ignores it, so a reboot cannot lock anyone out). --apply-sshd installs
#     it, runs `sshd -t`, reloads sshd and then fails unless `sshd -T`
#     (also for root/deploy connections, so Match blocks count) shows all
#     three values; it refuses unless deploy's authorized_keys is non-empty.
set -euo pipefail

# Everything runs from main(): with `bash -s` the rest of the script is still
# on stdin, so bash must parse all of it before any command can read stdin.
log() { printf '[vps-bootstrap] %s\n' "$*"; }
die() { printf '[vps-bootstrap] ERROR: %s\n' "$*" >&2; exit 1; }

reload_sshd() {
  if systemctl is-active --quiet ssh.service; then
    systemctl reload ssh.service
  elif systemctl is-active --quiet sshd.service; then
    systemctl reload sshd.service
  else
    log "sshd service is not running (socket activation): new connections read the new config"
  fi
}

# assert_sshd_hardened: the effective config (globally, and for root and
# deploy connections so Match blocks count) must deny root and password
# logins; a Match block or an earlier Include can override the drop-in.
assert_sshd_hardened() {
  local spec out
  for spec in "" "user=root,host=check.invalid,addr=203.0.113.1" \
    "user=$USER_NAME,host=check.invalid,addr=203.0.113.1"; do
    if [ -n "$spec" ]; then
      out="$(sshd -T -C "$spec" 2>/dev/null)" || out=""
    else
      out="$(sshd -T 2>/dev/null)" || out=""
    fi
    if ! { printf '%s\n' "$out" | grep -qx 'permitrootlogin no' \
      && printf '%s\n' "$out" | grep -qx 'passwordauthentication no' \
      && printf '%s\n' "$out" | grep -qx 'kbdinteractiveauthentication no'; }; then
      die "SSH hardening is not effective${spec:+ for $spec} (check the Include order and Match blocks in /etc/ssh/sshd_config)"
    fi
  done
  log "sshd -T confirms: permitrootlogin no, passwordauthentication no, kbdinteractiveauthentication no"
}

main() {
  APPLY_SSHD=0
  for arg in "$@"; do
    case "$arg" in
      --apply-sshd) APPLY_SSHD=1 ;;
      -h|--help)
        echo "usage: vps-bootstrap.sh [--apply-sshd]   (as root on the VPS; see the script header)"
        exit 0 ;;
      *) echo "unknown argument: $arg (usage: vps-bootstrap.sh [--apply-sshd])" >&2; exit 2 ;;
    esac
  done

  [ "$(uname -s)" = "Linux" ] || die "run this on the VPS (Linux), not on $(uname -s)"
  [ "$(id -u)" = 0 ] || die "run as root"

  USER_NAME=deploy
  SUDOERS=/etc/sudoers.d/90-deploy
  SSHD_DROPIN=/etc/ssh/sshd_config.d/00-hardening.conf
  SWAPFILE=/swapfile
  SWAP_SIZE_MIB=2048

  # 1. deploy user with passwordless sudo.
  if id "$USER_NAME" >/dev/null 2>&1; then
    log "user $USER_NAME exists"
  else
    log "creating user $USER_NAME"
    useradd --create-home --shell /bin/bash "$USER_NAME"
  fi
  passwd -l "$USER_NAME" >/dev/null 2>&1 || true
  HOME_DIR="$(getent passwd "$USER_NAME" | cut -d: -f6)"

  tmp="$(mktemp)"
  trap 'rm -f "$tmp"' EXIT
  printf '%s ALL=(ALL) NOPASSWD:ALL\n' "$USER_NAME" > "$tmp"
  if [ -f "$SUDOERS" ] && cmp -s "$tmp" "$SUDOERS"; then
    log "sudoers entry in place"
  else
    visudo -cf "$tmp" >/dev/null || die "generated sudoers entry failed visudo -c"
    install -m 0440 -o root -g root "$tmp" "$SUDOERS"
    log "installed $SUDOERS"
  fi
  visudo -c >/dev/null || die "visudo -c reports an invalid sudoers configuration"

  # 2. authorized_keys: merge root's keys into deploy's.
  install -d -m 0700 -o "$USER_NAME" -g "$USER_NAME" "$HOME_DIR/.ssh"
  AK="$HOME_DIR/.ssh/authorized_keys"
  [ -f "$AK" ] || install -m 0600 -o "$USER_NAME" -g "$USER_NAME" /dev/null "$AK"
  if [ -s /root/.ssh/authorized_keys ]; then
    added=0
    while IFS= read -r line || [ -n "$line" ]; do
      case "$line" in ''|'#'*) continue ;; esac
      if ! grep -qxF -- "$line" "$AK"; then
        printf '%s\n' "$line" >> "$AK"
        added=$((added + 1))
      fi
    done < /root/.ssh/authorized_keys
    log "authorized_keys: $added key(s) added from root"
  else
    log "WARNING: /root/.ssh/authorized_keys is empty or missing; add a key to $AK yourself"
  fi
  chown "$USER_NAME:$USER_NAME" "$AK"
  chmod 0600 "$AK"

  # 3. Remove monarx-agent.
  if dpkg-query -W -f='${Status}' monarx-agent 2>/dev/null | grep -q 'install ok installed'; then
    log "purging monarx-agent"
    systemctl disable --now monarx-agent >/dev/null 2>&1 || true
    DEBIAN_FRONTEND=noninteractive apt-get purge -y -qq monarx-agent </dev/null >/dev/null
  else
    log "monarx-agent not installed"
  fi
  # Its apt source and signing key go too: the key sits in trusted.gpg.d
  # (trusted for every source), so a package from that repository could
  # replace any system package on the next upgrade.
  for f in /etc/apt/sources.list.d/*monarx* /etc/apt/trusted.gpg.d/*monarx* \
    /etc/apt/keyrings/*monarx* /usr/share/keyrings/*monarx*; do
    if [ -e "$f" ]; then
      rm -f "$f"
      log "removed $f"
    fi
  done

  # 4. Swap.
  if swapon --show=NAME --noheadings 2>/dev/null | grep -qx "$SWAPFILE"; then
    log "swap $SWAPFILE active"
  else
    if [ ! -f "$SWAPFILE" ]; then
      log "creating ${SWAP_SIZE_MIB} MiB swap file $SWAPFILE"
      fallocate -l "${SWAP_SIZE_MIB}M" "$SWAPFILE" 2>/dev/null \
        || dd if=/dev/zero of="$SWAPFILE" bs=1M count="$SWAP_SIZE_MIB" status=none
      chmod 0600 "$SWAPFILE"
      mkswap "$SWAPFILE" >/dev/null
    fi
    swapon "$SWAPFILE"
    log "swap $SWAPFILE enabled"
  fi
  if ! grep -qE "^[[:space:]]*${SWAPFILE}[[:space:]]" /etc/fstab; then
    printf '%s none swap sw 0 0\n' "$SWAPFILE" >> /etc/fstab
    log "added $SWAPFILE to /etc/fstab"
  fi

  # 5. SSH hardening drop-in.
  if ! grep -qiE '^[[:space:]]*Include[[:space:]]+/etc/ssh/sshd_config\.d/\*\.conf' /etc/ssh/sshd_config; then
    log "WARNING: /etc/ssh/sshd_config does not include sshd_config.d/*.conf; the drop-in has no effect"
  fi
  install -d -m 0755 /etc/ssh/sshd_config.d
  cat > "$tmp" <<'CONF'
# Managed by scripts/vps-bootstrap.sh (prod-to-vps D2). Key-only SSH,
# no root login. Sorted before 50-cloud-init.conf so these values win.
PermitRootLogin no
PasswordAuthentication no
KbdInteractiveAuthentication no
CONF

  if [ "$APPLY_SSHD" = 1 ]; then
    [ -s "$AK" ] || die "refusing --apply-sshd: $AK is empty (you would be locked out)"
    if [ -f "$SSHD_DROPIN" ] && cmp -s "$tmp" "$SSHD_DROPIN"; then
      log "SSH hardening already applied"
    else
      backup=""
      if [ -f "$SSHD_DROPIN" ]; then backup="$(mktemp)"; cp -p "$SSHD_DROPIN" "$backup"; fi
      install -m 0644 -o root -g root "$tmp" "$SSHD_DROPIN"
      if ! sshd -t; then
        if [ -n "$backup" ]; then mv "$backup" "$SSHD_DROPIN"; else rm -f "$SSHD_DROPIN"; fi
        die "sshd -t failed; drop-in reverted, sshd not reloaded"
      fi
      [ -z "$backup" ] || rm -f "$backup"
      reload_sshd
      log "SSH hardening applied"
    fi
    rm -f "$SSHD_DROPIN.pending"
    log "effective settings (sshd -T):"
    sshd -T 2>/dev/null | grep -E '^(permitrootlogin|passwordauthentication|kbdinteractiveauthentication) ' \
      | sed 's/^/  /'
    assert_sshd_hardened
    cat <<'EOF'

[vps-bootstrap] verify from your machine (both must be refused):
  ssh -o BatchMode=yes root@<host> true
  ssh -o PubkeyAuthentication=no -o PreferredAuthentications=password,keyboard-interactive deploy@<host> true
and set `User deploy` for the host in ~/.ssh/config.
EOF
  else
    if [ -f "$SSHD_DROPIN" ] && cmp -s "$tmp" "$SSHD_DROPIN"; then
      log "SSH hardening already applied"
    else
      install -m 0644 -o root -g root "$tmp" "$SSHD_DROPIN.pending"
      log "staged $SSHD_DROPIN.pending (not active; sshd ignores it)"
      cat <<'EOF'

[vps-bootstrap] before --apply-sshd, keep this root session open and check
from a second terminal on your machine:
  ssh deploy@<host> 'sudo -n true && echo sudo-ok'   # must print sudo-ok
  ssh deploy@<host> 'cat ~/.ssh/authorized_keys | wc -l'
then apply (sshd -t + reload):
  ssh root@<host> 'bash -s -- --apply-sshd' < scripts/vps-bootstrap.sh
EOF
    fi
  fi
  log "done"
}

main "$@"
