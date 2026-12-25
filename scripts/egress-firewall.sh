#!/usr/bin/env bash
# Host firewall for the platform's egress network (gvisor-sandbox design D7).
#
# Tool sandboxes of agents with internet access are attached to the Docker
# bridge network `agents-net` (`[sandbox]` network; interface `agents-net`).
# Docker lets such containers reach the host itself, the cloud metadata
# service (169.254.169.254) and every private network the host can reach.
# This script limits that bridge to the public Internet:
#
# - chain AGENTS-FWD-<interface>, jumped to from DOCKER-USER for traffic
#   arriving on the bridge: rejects 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10,
#   127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.0.0.0/24,
#   192.168.0.0/16, 198.18.0.0/15, multicast and reserved ranges, and every
#   connection Docker's port mapping redirected (DNAT), i.e. one to a port
#   published on any of the host's addresses;
# - chain AGENTS-IN-<interface>, jumped to from INPUT: rejects every new
#   connection from the bridge to the host itself (all of its addresses);
# - the same for IPv6 with ip6tables when available (fc00::/7, fe80::/10,
#   ::1, multicast, IPv4-mapped; and the host itself);
# - DNS (port 53) to the allowed resolvers is accepted: the host's own
#   resolvers (what gVisor sandboxes use when `[sandbox] dns` is not set) and
#   every --dns server (set them to `[sandbox] dns`). Replies to accepted
#   connections are accepted.
#
# Rejections use ICMP "administratively prohibited", so a blocked connect
# fails at once with EHOSTUNREACH (also under gVisor). agentsd's startup
# probe treats that as blocked, while a TCP reset ("connection refused")
# counts as reachable.
#
# The rules only match the egress bridge's interface; other containers and
# the host's own traffic are not affected. They apply equally to runc and
# runsc (gVisor's network stack sends its packets out through the same veth).
# The rules do not survive a reboot or a firewall reset: see
# docs/deployment.md ("對外連線防火牆") for a systemd unit.
#
# Usage (as root):
#   scripts/egress-firewall.sh [--network NAME | --interface IF] [--dns IP]...
#                              [--no-host-dns] [--check | --remove]
#
#   (no mode)     install or update the rules (idempotent, atomic per table)
#   --check       exit 0 when the installed rules match and no rule before
#                 the jumps (DOCKER-USER / INPUT) may match the interface,
#                 1 otherwise
#   --remove      remove the rules and chains of this interface
#   --network     Docker network name (default agents-net). agentsd names the
#                 bridge interface after the network when the name is a
#                 valid interface name (at most 15 characters), so that name
#                 is used whether or not the network exists yet; for longer
#                 names the interface is read with `docker network inspect`
#   --interface   the bridge interface, instead of --network
#   --dns IP      also allow DNS to IP (repeatable)
#   --no-host-dns do not allow the host's own resolvers
set -euo pipefail

NETWORK="agents-net"
IFACE=""
MODE="install"
DNS=()
HOST_DNS=1

die() {
  echo "egress-firewall: $*" >&2
  exit 2
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --network) NETWORK="${2:?--network needs a value}"; shift 2 ;;
    --interface) IFACE="${2:?--interface needs a value}"; shift 2 ;;
    --dns) DNS+=("${2:?--dns needs a value}"); shift 2 ;;
    --no-host-dns) HOST_DNS=0; shift ;;
    --check) MODE="check"; shift ;;
    --remove) MODE="remove"; shift ;;
    -h|--help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1 (see --help)" ;;
  esac
done

[[ $(id -u) -eq 0 ]] || die "must run as root"
command -v iptables >/dev/null || die "iptables not found"

valid_iface() { [[ "$1" =~ ^[A-Za-z0-9_.-]{1,15}$ && "$1" != "." && "$1" != ".." ]]; }

resolve_iface() {
  if [[ -n "$IFACE" ]]; then
    :
  elif command -v docker >/dev/null && docker network inspect "$NETWORK" >/dev/null 2>&1; then
    IFACE="$(docker network inspect -f '{{index .Options "com.docker.network.bridge.name"}}' "$NETWORK")"
    if [[ -z "$IFACE" || "$IFACE" == "<no value>" ]]; then
      local id
      id="$(docker network inspect -f '{{.Id}}' "$NETWORK")"
      if valid_iface "$NETWORK"; then
        # Created by an older agentsd with Docker's default interface name;
        # agentsd recreates it as $NETWORK when nothing is attached (at its
        # next start). Target the name it will have.
        echo "egress-firewall: note: network $NETWORK uses interface br-${id:0:12};" \
          "agentsd recreates it with interface $NETWORK at its next start" \
          "(or remove it now with \`docker network rm $NETWORK\` while agentsd is stopped)" >&2
        IFACE="$NETWORK"
      else
        IFACE="br-${id:0:12}"
      fi
    fi
  elif valid_iface "$NETWORK"; then
    IFACE="$NETWORK"
  else
    die "network $NETWORK does not exist and its name is not an interface name; pass --interface"
  fi
  valid_iface "$IFACE" || die "invalid interface name: $IFACE"
}
resolve_iface

FWD="AGENTS-FWD-$IFACE"
IN="AGENTS-IN-$IFACE"

is_v6() { [[ "$1" == *:* ]]; }

# The host's resolvers, as agentsd picks them for gVisor sandboxes: the
# nameservers of /etc/resolv.conf, or of systemd-resolved's upstream file
# when the former only names a loopback stub.
host_resolvers() {
  local f
  for f in /etc/resolv.conf /run/systemd/resolve/resolv.conf; do
    [[ -r "$f" ]] || continue
    local found
    found="$(awk '$1 == "nameserver" { print $2 }' "$f" \
      | grep -E '^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$' \
      | grep -Ev '^(127\.|0\.|169\.254\.)' || true)"
    if [[ -n "$found" ]]; then
      echo "$found"
      return
    fi
  done
}

ALLOW_DNS=("${DNS[@]+"${DNS[@]}"}")
if [[ $HOST_DNS -eq 1 ]]; then
  while read -r r; do
    [[ -n "$r" ]] && ALLOW_DNS+=("$r")
  done < <(host_resolvers)
fi

BLOCK4=(0.0.0.0/8 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16 172.16.0.0/12
  192.0.0.0/24 192.168.0.0/16 198.18.0.0/15 224.0.0.0/4 240.0.0.0/4)
BLOCK6=(::/128 ::1/128 ::ffff:0:0/96 fc00::/7 fe80::/10 ff00::/8)

# Rules of a chain, one per line, without the "-A CHAIN" prefix.
fwd_rules() { # $1 = 4 or 6
  local reject block dns a
  if [[ $1 == 4 ]]; then
    reject="-j REJECT --reject-with icmp-admin-prohibited"
    block=("${BLOCK4[@]}")
  else
    reject="-j REJECT --reject-with icmp6-adm-prohibited"
    block=("${BLOCK6[@]}")
  fi
  echo "-m conntrack --ctstate RELATED,ESTABLISHED -j RETURN"
  for dns in "${ALLOW_DNS[@]+"${ALLOW_DNS[@]}"}"; do
    if { [[ $1 == 6 ]] && is_v6 "$dns"; } || { [[ $1 == 4 ]] && ! is_v6 "$dns"; }; then
      echo "-d $dns -p udp -m udp --dport 53 -j RETURN"
      echo "-d $dns -p tcp -m tcp --dport 53 -j RETURN"
    fi
  done
  # A connection to a port Docker publishes on one of the host's addresses
  # is redirected (DNAT) to that container; the host's own addresses are
  # otherwise only reachable through INPUT (the AGENTS-IN chain).
  echo "-m conntrack --ctstate DNAT $reject"
  for a in "${block[@]}"; do
    echo "-d $a $reject"
  done
}

in_rules() { # $1 = 4 or 6
  local reject dns
  if [[ $1 == 4 ]]; then
    reject="-j REJECT --reject-with icmp-admin-prohibited"
  else
    reject="-j REJECT --reject-with icmp6-adm-prohibited"
  fi
  echo "-m conntrack --ctstate RELATED,ESTABLISHED -j RETURN"
  for dns in "${ALLOW_DNS[@]+"${ALLOW_DNS[@]}"}"; do
    if { [[ $1 == 6 ]] && is_v6 "$dns"; } || { [[ $1 == 4 ]] && ! is_v6 "$dns"; }; then
      echo "-d $dns -p udp -m udp --dport 53 -j RETURN"
      echo "-d $dns -p tcp -m tcp --dport 53 -j RETURN"
    fi
  done
  echo "$reject"
}

ipt() { # $1 = 4 or 6, rest = arguments
  local v=$1
  shift
  if [[ $v == 4 ]]; then iptables -w "$@"; else ip6tables -w "$@"; fi
}

restore() { # $1 = 4 or 6, stdin = rules
  if [[ $1 == 4 ]]; then iptables-restore -w --noflush; else ip6tables-restore -w --noflush; fi
}

has_chain() { ipt "$1" -S "$2" >/dev/null 2>&1; }

families() {
  echo 4
  if command -v ip6tables >/dev/null && ip6tables -w -S INPUT >/dev/null 2>&1; then
    echo 6
  fi
}

# Where traffic forwarded from the bridge is hooked: Docker's DOCKER-USER
# chain (kept across Docker restarts). Without IPv6 support in Docker the
# ip6tables DOCKER-USER chain may be missing; FORWARD is used then.
fwd_hook_chain() {
  if has_chain "$1" DOCKER-USER; then
    echo DOCKER-USER
  elif [[ $1 == 6 ]]; then
    echo FORWARD
  else
    die "iptables chain DOCKER-USER is missing: start Docker (with its iptables firewall backend) first"
  fi
}

install() {
  local v=$1 hook
  hook="$(fwd_hook_chain "$v")"
  {
    echo "*filter"
    # Declaring an existing chain with --noflush flushes it in the same
    # transaction, so the chain is never empty while it is replaced.
    echo ":$FWD - [0:0]"
    echo ":$IN - [0:0]"
    fwd_rules "$v" | sed "s/^/-A $FWD /"
    in_rules "$v" | sed "s/^/-A $IN /"
    ipt "$v" -C "$hook" -i "$IFACE" -j "$FWD" 2>/dev/null || echo "-I $hook 1 -i $IFACE -j $FWD"
    ipt "$v" -C INPUT -i "$IFACE" -j "$IN" 2>/dev/null || echo "-I INPUT 1 -i $IFACE -j $IN"
    echo "COMMIT"
  } | restore "$v"
}

remove() {
  local v=$1 hook
  for hook in DOCKER-USER FORWARD; do
    has_chain "$v" "$hook" || continue
    while ipt "$v" -C "$hook" -i "$IFACE" -j "$FWD" 2>/dev/null; do
      ipt "$v" -D "$hook" -i "$IFACE" -j "$FWD"
    done
  done
  while ipt "$v" -C INPUT -i "$IFACE" -j "$IN" 2>/dev/null; do
    ipt "$v" -D INPUT -i "$IFACE" -j "$IN"
  done
  local c
  for c in "$FWD" "$IN"; do
    if has_chain "$v" "$c"; then
      ipt "$v" -F "$c"
      ipt "$v" -X "$c"
    fi
  done
}

PROBLEMS=()
check_chain() { # $1 = family, $2 = chain, stdin = expected rules
  local v=$1 c=$2 rule expected=0 actual
  if ! has_chain "$v" "$c"; then
    PROBLEMS+=("IPv$v chain $c is missing")
    return
  fi
  while read -r rule; do
    [[ -z "$rule" ]] && continue
    expected=$((expected + 1))
    # shellcheck disable=SC2086 # rules are word lists without spaces in words
    ipt "$v" -C "$c" $rule 2>/dev/null || PROBLEMS+=("IPv$v $c lacks: $rule")
  done
  actual="$(ipt "$v" -S "$c" | grep -c '^-A' || true)"
  [[ "$actual" == "$expected" ]] || PROBLEMS+=("IPv$v $c has $actual rules, expected $expected")
}

# Rules of chain $2 that come before the first rule "$3" and may match
# packets arriving on $IFACE: such a rule could accept (or divert) the
# bridge's traffic before the platform's chain sees it. Only rules that
# match one other, exact input interface are known not to.
check_first() { # $1 = family, $2 = chain, $3 = the jump rule (without -A CHAIN)
  local v=$1 c=$2 jump=$3 line rest found=0
  while IFS= read -r line; do
    [[ "$line" == "-A $c "* ]] || continue
    rest="${line#"-A $c "}"
    if [[ "$rest" == "$jump" ]]; then
      found=1
      break
    fi
    if [[ " $rest " =~ \ -i\ ([^ ]+)\  && " $rest " != *" ! -i "* ]]; then
      local other="${BASH_REMATCH[1]}"
      [[ "$other" != "$IFACE" && "$other" != *+ ]] && continue
    fi
    PROBLEMS+=("IPv$v $c: a rule before the jump to the platform's chain may match $IFACE: $rest")
  done < <(ipt "$v" -S "$c" 2>/dev/null)
  [[ $found -eq 1 ]] || PROBLEMS+=("IPv$v $c does not jump to ${jump##* } for $IFACE")
}

check() {
  local v=$1 hook
  hook="$(fwd_hook_chain "$v")"
  check_first "$v" "$hook" "-i $IFACE -j $FWD"
  check_first "$v" INPUT "-i $IFACE -j $IN"
  check_chain "$v" "$FWD" < <(fwd_rules "$v")
  check_chain "$v" "$IN" < <(in_rules "$v")
}

case "$MODE" in
  install)
    for v in $(families); do install "$v"; done
    echo "egress-firewall: rules installed for interface $IFACE (network $NETWORK); allowed DNS: ${ALLOW_DNS[*]:-none}"
    ;;
  remove)
    for v in $(families); do remove "$v"; done
    echo "egress-firewall: rules removed for interface $IFACE"
    ;;
  check)
    for v in $(families); do check "$v"; done
    if [[ ${#PROBLEMS[@]} -gt 0 ]]; then
      printf 'egress-firewall: %s\n' "${PROBLEMS[@]}" >&2
      echo "egress-firewall: rules for $IFACE are missing or outdated; run $0 without --check" >&2
      exit 1
    fi
    if ! ip link show "$IFACE" >/dev/null 2>&1; then
      echo "egress-firewall: note: interface $IFACE does not exist yet (agentsd creates it)"
    fi
    echo "egress-firewall: OK: rules for interface $IFACE are installed"
    ;;
esac
