#!/usr/bin/env bash
# Install a Hashu mine on a fresh Linux server (Ubuntu/Debian), as root:
#
#   curl -fsSL https://raw.githubusercontent.com/asherp/hashu/main/deploy/install.sh | sudo bash
#   # or, from a checkout:  sudo deploy/install.sh
#
# What it does:
#   1. Installs git, curl, openssl and Docker Engine + Compose if missing.
#   2. Clones the code to $HASHU_DIR (default /opt/hashu), or updates it.
#   3. Writes deploy/.env (mode 600) unless it already exists (then the
#      running mine is updated with deploy/deploy.sh --force instead: it
#      backs up the mint data first; open redemptions resume): asks for the
#      mine's domain and idle pool, generates the phoenixd and database
#      passwords and an operator password (or hashes the one you give).
#      Nothing defaults to another operator's domain, pool or account.
#   4. Checks the settings (compose names any required variable missing),
#      warns if the domain doesn't resolve to this machine yet.
#   5. Pulls the published images and starts the stack.
#   6. With --auto-update, installs a systemd timer that runs
#      deploy/deploy.sh --git --force every 15 minutes (backs up the mint
#      data, restarts only what changed; open redemptions resume from the
#      ledger after the restart, so it never waits for them).
#
# Answers can come from the environment instead of prompts, which is how
# cloud-init runs it (deploy/cloud-init.yaml): HASHU_DOMAIN, HASHU_UPSTREAM,
# OPERATOR_PASSWORD (optional, generated if unset), and optionally
# HASHU_MINT_NAME, HASHU_MINT_CONTACT. Without a terminal, a missing
# required answer stops the install with its name.
#
# Options: --auto-update, --no-start (write .env and pull, don't start),
# --no-swap (don't add 1 GB of swap on machines under 3 GB of RAM).
# Environment: HASHU_DIR (default: this checkout, or /opt/hashu when piped),
# HASHU_REPO, HASHU_REF (branch, default main).
#
# Everything is inside main(), so a download cut off halfway runs nothing.

set -euo pipefail

# Run from a checkout (sudo deploy/install.sh): install there. Piped from
# curl: clone to /opt/hashu.
if [ -z "${HASHU_DIR:-}" ] && [ -n "${BASH_SOURCE[0]:-}" ] \
  && [ -f "$(dirname "${BASH_SOURCE[0]}")/docker-compose.yml" ] \
  && [ -d "$(dirname "${BASH_SOURCE[0]}")/../.git" ]; then
  HASHU_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
fi
HASHU_DIR=${HASHU_DIR:-/opt/hashu}
HASHU_REPO=${HASHU_REPO:-https://github.com/asherp/hashu}
HASHU_REF=${HASHU_REF:-main}

say() { printf '\033[1m==> %s\033[0m\n' "$*"; }
warn() { printf 'install: warning: %s\n' "$*" >&2; }
die() { printf 'install: %s\n' "$*" >&2; exit 1; }

# A bare host name: letters, digits, dots and dashes, at least one dot.
valid_domain() {
  [[ "$1" =~ ^[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?(\.[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?)+$ ]]
}

# A Stratum URL hashu accepts as HASHU_UPSTREAM: scheme://host:port.
valid_upstream() {
  [[ "$1" =~ ^(stratum\+tcp|stratum\+ssl|stratum2\+tcp)://[A-Za-z0-9.-]+:[0-9]{1,5}(/.*)?$ ]]
}

# Can we ask the person? (curl | bash has a pipe on stdin, but /dev/tty.)
have_tty() { [ -z "${HASHU_NONINTERACTIVE:-}" ] && { : </dev/tty; } 2>/dev/null; }

# ask VAR "question" validator "hint": keep $VAR if set and valid, else
# prompt (repeating until valid), else fail naming the variable.
ask() {
  local var=$1 question=$2 check=$3 hint=$4 value
  value=${!var:-}
  if [ -n "$value" ]; then
    "$check" "$value" || die "$var=$value is not valid: $hint"
    return
  fi
  have_tty || die "$var is required: $hint (set it in the environment when there is no terminal)"
  while :; do
    printf '%s\n  %s\n> ' "$question" "$hint" >/dev/tty
    IFS= read -r value </dev/tty || die "no answer for $var"
    if "$check" "$value"; then break; fi
    printf 'That is not valid. %s\n' "$hint" >/dev/tty
  done
  printf -v "$var" '%s' "$value"
}

random_hex() { openssl rand -hex 32; }

# The operator password's bcrypt hash, from Caddy (the same check the
# mint does). Read from stdin so the password never shows in `ps`.
hash_password() {
  printf '%s\n' "$1" | docker run --rm -i caddy:2 caddy hash-password
}

# set_env FILE KEY VALUE: replace KEY=... in FILE (first line only), or
# append it. Values go in single quotes, so '$' in a bcrypt hash is kept.
set_env() {
  local file=$1 key=$2 value=$3 tmp
  [[ "$value" != *"'"* ]] || die "$key must not contain a single quote"
  tmp=$(mktemp)
  awk -v k="$key" -v line="$key='$value'" '
    !done && ($0 ~ "^" k "=") { print line; done = 1; next }
    { print }
    END { if (!done) print line }
  ' "$file" >"$tmp"
  cat "$tmp" >"$file"
  rm -f "$tmp"
}

# write_env FILE: the .env from .env.example plus the answers and fresh
# secrets. Prints the operator password if one was generated.
write_env() {
  local file=$1 example generated=""
  example="$(dirname "$file")/.env.example"
  [ -f "$example" ] || die "missing $example"
  ( umask 077; cp "$example" "$file" )
  chmod 600 "$file"
  set_env "$file" HASHU_DOMAIN "$HASHU_DOMAIN"
  set_env "$file" HASHU_UPSTREAM "$HASHU_UPSTREAM"
  set_env "$file" PHOENIXD_PASSWORD "$(random_hex)"
  set_env "$file" PHOENIXD_LIMITED_PASSWORD "$(random_hex)"
  set_env "$file" OPS_DB_PASSWORD "$(random_hex)"
  if [ -z "${OPERATOR_PASSWORD:-}" ]; then
    OPERATOR_PASSWORD=$(openssl rand -base64 18 | tr -d '/+=' | cut -c1-20)
    generated=$OPERATOR_PASSWORD
  fi
  local hash
  hash=$(hash_password "$OPERATOR_PASSWORD")
  [[ "$hash" == \$2* ]] || die "could not hash the operator password with caddy (got: $hash)"
  set_env "$file" OPERATOR_PASSWORD_HASH "$hash"
  [ -z "${HASHU_MINT_NAME:-}" ] || set_env "$file" HASHU_MINT_NAME "$HASHU_MINT_NAME"
  [ -z "${HASHU_MINT_CONTACT:-}" ] || set_env "$file" HASHU_MINT_CONTACT "$HASHU_MINT_CONTACT"
  printf '%s' "$generated"
}

# Warn (never fail) when the domain doesn't point here yet: Caddy keeps
# retrying its certificate, and Let's Encrypt rate-limits repeated misses.
check_dns() {
  local domain=$1 resolved here
  resolved=$(getent ahostsv4 "$domain" 2>/dev/null | awk '{print $1}' | sort -u | tr '\n' ' ' || true)
  if [ -z "$resolved" ]; then
    warn "$domain does not resolve yet. Add an A record pointing at this machine; until then <ip-with-dashes>.sslip.io works as HASHU_DOMAIN."
    return
  fi
  here=" $(hostname -I 2>/dev/null) "
  for ip in $resolved; do
    [[ "$here" == *" $ip "* ]] && return
  done
  warn "$domain resolves to $resolved, not to an address of this machine ($(hostname -I 2>/dev/null)). Fine behind a reserved/floating IP or NAT; otherwise fix the A record."
}

install_packages() {
  local missing=()
  for cmd in git curl openssl; do
    command -v "$cmd" >/dev/null 2>&1 || missing+=("$cmd")
  done
  if [ ${#missing[@]} -gt 0 ]; then
    say "installing ${missing[*]}"
    command -v apt-get >/dev/null 2>&1 || die "please install ${missing[*]} first"
    apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "${missing[@]}" >/dev/null
  fi
  if ! command -v docker >/dev/null 2>&1 || ! docker compose version >/dev/null 2>&1; then
    say "installing Docker Engine + Compose (get.docker.com)"
    curl -fsSL https://get.docker.com | sh >/dev/null
  fi
  docker compose version >/dev/null 2>&1 || die "docker compose is not available after installing Docker"
}

add_swap() {
  local mem_kb
  mem_kb=$(awk '/^MemTotal:/ {print $2}' /proc/meminfo)
  [ "$mem_kb" -lt 3000000 ] || return 0
  [ "$(awk 'NR > 1' /proc/swaps | wc -l)" -eq 0 ] || return 0
  say "adding 1 GB of swap (phoenixd's JVM wants headroom on small machines)"
  fallocate -l 1G /swapfile && chmod 600 /swapfile && mkswap /swapfile >/dev/null && swapon /swapfile
  grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >>/etc/fstab
}

# The timer's service. --force: redemptions can last days, and each one
# resumes from the ledger after a restart, so deploys don't wait for them.
deploy_service_unit() {
  cat <<UNIT
[Unit]
Description=Deploy new Hashu images
After=docker.service network-online.target
Wants=network-online.target

[Service]
Type=oneshot
ExecStart=$HASHU_DIR/deploy/deploy.sh --git --force
# 75: another deploy (e.g. from GitHub) holds the lock; the next run retries.
SuccessExitStatus=75
UNIT
}

install_timer() {
  say "installing the auto-update timer (hashu-deploy.timer)"
  deploy_service_unit >/etc/systemd/system/hashu-deploy.service
  cat >/etc/systemd/system/hashu-deploy.timer <<UNIT
[Unit]
Description=Check for new Hashu images every 15 minutes

[Timer]
OnBootSec=5min
OnUnitActiveSec=15min
RandomizedDelaySec=2min

[Install]
WantedBy=timers.target
UNIT
  systemctl daemon-reload
  systemctl enable --now hashu-deploy.timer >/dev/null
}

main() {
  local auto_update=false start=true swap=true generated="" env_file user existing=false code
  while [ $# -gt 0 ]; do
    case "$1" in
      --auto-update) auto_update=true ;;
      --no-start) start=false ;;
      --no-swap) swap=false ;;
      -h|--help) sed -n '2,/^set -euo/{/^set -euo/d;s/^# \{0,1\}//;p}' "${BASH_SOURCE[0]:-$0}"; return 0 ;;
      *) die "unknown option: $1 (see --help)" ;;
    esac
    shift
  done
  [ "$(id -u)" -eq 0 ] || die "run as root (sudo)"

  install_packages
  $swap && add_swap

  if [ -d "$HASHU_DIR/.git" ]; then
    say "updating $HASHU_DIR"
    git -C "$HASHU_DIR" pull --ff-only --quiet
  else
    say "cloning $HASHU_REPO into $HASHU_DIR"
    git clone --quiet --branch "$HASHU_REF" "$HASHU_REPO" "$HASHU_DIR"
  fi
  cd "$HASHU_DIR/deploy"
  env_file=$PWD/.env

  if [ -f "$env_file" ]; then
    say "keeping the existing $env_file"
    existing=true
    HASHU_DOMAIN=$(sed -n "s/^HASHU_DOMAIN=['\"]\{0,1\}\([^'\"]*\).*/\1/p" "$env_file" | tail -n1)
  else
    ask HASHU_DOMAIN "Public host name of this mine (an A record pointing at this machine)?" \
      valid_domain "a bare host name like mint.example.com, or <ip-with-dashes>.sslip.io"
    ask HASHU_UPSTREAM "Pool your rigs mine to when no redemption needs them?" \
      valid_upstream "stratum+tcp://host:port or stratum+ssl://host:port; rigs' usernames pass through, so they must be valid there"
    say "writing $env_file (passwords generated, mode 600)"
    generated=$(write_env "$env_file")
  fi

  docker compose config --quiet || die "fix $env_file (above), then run this again"
  [ -z "${HASHU_DOMAIN:-}" ] || check_dns "$HASHU_DOMAIN"

  if $existing && $start; then
    # A running mine: update it with deploy.sh (backs up the mint data
    # before a new mint image; open redemptions resume after the restart).
    say "updating the running mine with deploy.sh"
    code=0
    ./deploy.sh --force || code=$?
    case $code in
      0) ;;
      75) warn "not updated yet: another deploy is running. $( $auto_update && echo 'The timer retries every 15 minutes' || echo 'Run deploy/deploy.sh later')." ;;
      *) die "deploy.sh failed (exit $code)" ;;
    esac
  else
    say "pulling images"
    docker compose pull --quiet
    if $start; then
      say "starting (phoenixd may take a few minutes to reach its Lightning peer)"
      docker compose up -d --no-build
    fi
  fi
  $auto_update && install_timer

  user=$(sed -n "s/^OPERATOR_USER=['\"]\{0,1\}\([^'\"]*\).*/\1/p" "$env_file" | tail -n1)
  cat <<DONE

Hashu is installed in $HASHU_DIR.

  Mine:       https://${HASHU_DOMAIN:-<HASHU_DOMAIN>}/
  Operator:   https://${HASHU_DOMAIN:-<HASHU_DOMAIN>}/operator/  (user: ${user:-operator})
  Stratum:    stratum+tcp://${HASHU_DOMAIN:-<HASHU_DOMAIN>}:3335
DONE
  [ -z "$generated" ] || printf '  Operator password (shown once, store it now): %s\n' "$generated"
  cat <<DONE

Next:
  - Open ports 22, 80, 443 (tcp+udp) and 3335/tcp in your cloud firewall.
  - Back up the two seeds (deploy/README.md, step 4):
      cd $HASHU_DIR/deploy && docker compose exec phoenixd cat /phoenix/.phoenix/seed.dat
      cd $HASHU_DIR/deploy && docker compose exec hashu cat /data/seed.hex
  - Optional settings (payment rails, pricing, your rigs' secret): edit
    deploy/.env, then: cd $HASHU_DIR/deploy && docker compose up -d
  - Updates: $HASHU_DIR/deploy/deploy.sh --git$($auto_update && printf ' (runs every 15 minutes)')
DONE
}

# Tests source this file with HASHU_INSTALL_LIB=1 to call the functions.
[ -n "${HASHU_INSTALL_LIB:-}" ] || main "$@"
