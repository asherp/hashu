#!/usr/bin/env bash
# Checks are eval'd strings (single quotes on purpose); install.sh's
# variables are set for the functions it defines.
# shellcheck disable=SC2016,SC2034
# Tests for deploy/deploy.sh and deploy/install.sh, with a fake `docker`
# (tests/docker-stub.sh) so they need no Docker daemon. Run: deploy/tests/run.sh
set -uo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
DEPLOY=$(cd "$HERE/.." && pwd)
pass=0 fail=0

ok() { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
not_ok() { fail=$((fail + 1)); printf 'FAIL %s\n%s\n' "$1" "${2:-}"; }

# A scratch deploy dir holding a copy of deploy.sh, a .env and the stub
# as `docker` first on PATH. Sets $T, $CALLS, $OUT, $CODE via run_deploy.
setup() {
  T=$(mktemp -d)
  mkdir -p "$T/deploy" "$T/bin"
  cp "$DEPLOY/deploy.sh" "$T/deploy/"
  echo "HASHU_DOMAIN=mint.example.com" >"$T/deploy/.env"
  cp "$HERE/docker-stub.sh" "$T/bin/docker"
  CALLS=$T/calls
  : >"$CALLS"
  export CALLS SERVICES="phoenixd ops-db hashu relay caddy" NEW_IMAGES="" NEW_CONFIG="" \
    STOPPED="" ACTIVE=0 FAIL="" HASHU_DEPLOY_POLL=1 HASHU_DEPLOY_HEALTH_WAIT=0
}
run_deploy() {
  OUT=$(PATH="$T/bin:$PATH" "$T/deploy/deploy.sh" "$@" 2>&1)
  CODE=$?
}
called() { grep -qxF -- "$1" "$CALLS"; }
called_like() { grep -q -- "$1" "$CALLS"; }

check() { # name condition...
  local name=$1; shift
  if "$@"; then ok "$name"; else not_ok "$name" "exit=$CODE
$OUT
calls:
$(cat "$CALLS")"; fi
}

# ---------------------------------------------------------------- deploy.sh

setup; rm "$T/deploy/.env"; run_deploy
check "deploy: refuses without .env" eval '[ $CODE -eq 1 ] && [[ "$OUT" == *"no "*".env"* ]]'

setup; run_deploy --bogus
check "deploy: unknown option is a usage error" eval '[ $CODE -eq 2 ]'

setup; run_deploy --wait soon
check "deploy: --wait needs a number" eval '[ $CODE -eq 2 ]'

setup; run_deploy --help
check "deploy: --help prints usage" eval '[ $CODE -eq 0 ] && [[ "$OUT" == *"Guarded deploy"* ]]'

setup; FAIL=config run_deploy
check "deploy: invalid .env stops before pulling" eval '[ $CODE -eq 1 ] && ! called "compose pull --quiet"'

setup; FAIL=pull run_deploy
check "deploy: failed pull stops" eval '[ $CODE -eq 1 ] && [[ "$OUT" == *"pull failed"* ]]'

setup; run_deploy
check "deploy: nothing changed is a no-op" eval '[ $CODE -eq 0 ] && [[ "$OUT" == *"already up to date"* ]] && ! called_like "^compose up"'

setup; NEW_IMAGES=caddy ACTIVE=3 run_deploy
check "deploy: wallet-only restarts caddy alone, without waiting" eval '[ $CODE -eq 0 ] && called "compose up -d --no-build --no-deps caddy" && ! called_like "exec -T" && ! called_like "^run "'

setup; NEW_IMAGES=hashu run_deploy
check "deploy: new mint image backs up, then restarts hashu only" eval '[ $CODE -eq 0 ] && called "compose stop hashu" && called "compose up -d --no-build --no-deps hashu" && ls "$T/deploy/backups"/hashu_data-*-0123456789ab.tgz >/dev/null'
check "deploy: backup stops hashu before archiving and starts it after" eval '[ "$(grep -n "stop hashu" "$CALLS" | cut -d: -f1)" -lt "$(grep -n "^run " "$CALLS" | cut -d: -f1)" ] && [ "$(grep -n "^run " "$CALLS" | cut -d: -f1)" -lt "$(grep -n "^compose up" "$CALLS" | cut -d: -f1)" ]'
check "deploy: backup is private" eval '[ "$(stat -c %a "$T/deploy/backups")" = 700 ] && [ "$(stat -c %a "$T/deploy/backups"/hashu_data-*.tgz)" = 600 ]'

setup; NEW_IMAGES=hashu ACTIVE=2 run_deploy --wait 0
check "deploy: open redemptions defer the deploy (exit 75)" eval '[ $CODE -eq 75 ] && [[ "$OUT" == *"or --force)" ]] && ! called_like "^compose up" && ! called "compose stop hashu"'

setup; NEW_IMAGES=hashu ACTIVE=2 run_deploy --wait 2
check "deploy: waits, then gives up" eval '[ $CODE -eq 75 ] && [ "$(grep -c "exec -T" "$CALLS")" -ge 2 ]'

setup; NEW_IMAGES=hashu ACTIVE=2 run_deploy --force
check "deploy: --force deploys with redemptions open" eval '[ $CODE -eq 0 ] && called "compose up -d --no-build --no-deps hashu"'

setup; NEW_IMAGES=relay ACTIVE=1 run_deploy --wait 0
check "deploy: a new relay also waits (miners reconnect)" eval '[ $CODE -eq 75 ]'

setup; NEW_CONFIG=phoenixd run_deploy
check "deploy: changed compose definition counts, no backup without hashu" eval '[ $CODE -eq 0 ] && called "compose up -d --no-build --no-deps phoenixd" && ! called_like "^run "'

setup; STOPPED=hashu NEW_IMAGES=hashu ACTIVE="" run_deploy
check "deploy: hashu down: deploys without waiting or backup, then fails the health check" eval '[ $CODE -eq 1 ] && called "compose up -d --no-build --no-deps hashu" && ! called "compose stop hashu" && [[ "$OUT" == *"did not answer"* ]]'

setup; NEW_IMAGES="hashu caddy" run_deploy --dry-run
check "deploy: --dry-run changes nothing" eval '[ $CODE -eq 0 ] && [[ "$OUT" == *"would run: docker compose up -d --no-build --no-deps hashu caddy"* ]] && ! called_like "^compose up" && ! called_like "^run "'

setup; NEW_IMAGES=hashu run_deploy --no-backup
check "deploy: --no-backup skips the archive" eval '[ $CODE -eq 0 ] && ! called_like "^run " && ! called "compose stop hashu"'

setup; NEW_IMAGES=hashu FAIL=backup run_deploy
check "deploy: failed backup restarts the old mint and deploys nothing" eval '[ $CODE -eq 1 ] && called "compose start hashu" && ! called_like "^compose up"'

setup; mkdir -p "$T/deploy/backups"
for i in 1 2 3 4; do : >"$T/deploy/backups/hashu_data-2026010${i}T000000Z-old.tgz"; done
NEW_IMAGES=hashu HASHU_BACKUP_KEEP=2 run_deploy
check "deploy: keeps only the newest HASHU_BACKUP_KEEP archives" eval '[ $CODE -eq 0 ] && [ "$(ls "$T/deploy/backups" | wc -l)" -eq 2 ] && [ -e "$T/deploy/backups/hashu_data-20260104T000000Z-old.tgz" ]'

if command -v flock >/dev/null; then
  setup; exec 8>"$T/deploy/.deploy.lock"; flock -n 8
  NEW_IMAGES=hashu run_deploy
  check "deploy: a second concurrent deploy exits 75" eval '[ $CODE -eq 75 ] && [[ "$OUT" == *"another deploy"* ]]'
  exec 8>&-
fi

# --------------------------------------------------------------- install.sh

# shellcheck source=/dev/null
HASHU_INSTALL_LIB=1 source "$DEPLOY/install.sh"
set +e +u

for d in mint.example.com 203-0-113-7.sslip.io a.b; do
  check "install: accepts domain $d" valid_domain "$d"
done
for d in "" localhost https://mint.example.com mint.example.com/ "mint example.com" -bad.example.com; do
  check "install: rejects domain '$d'" eval '! valid_domain "$d"'
done
for u in stratum+tcp://solo.ckpool.org:3333 stratum+ssl://stratum.braiins.com:3443 stratum2+tcp://pool.example:34254; do
  check "install: accepts upstream $u" valid_upstream "$u"
done
for u in "" solo.ckpool.org:3333 http://pool:3333 stratum+tcp://pool stratum+tcp://pool:port; do
  check "install: rejects upstream '$u'" eval '! valid_upstream "$u"'
done

T=$(mktemp -d)
printf 'A=1\nOPERATOR_PASSWORD_HASH=placeholder\n# HASHU_MINT_NAME=x\n' >"$T/f"
set_env "$T/f" OPERATOR_PASSWORD_HASH '$2a$14$abc/def'
set_env "$T/f" HASHU_MINT_NAME 'My mine'
check "install: set_env replaces in place, quotes, appends new keys" eval \
  '[ "$(cat "$T/f")" = "A=1
OPERATOR_PASSWORD_HASH='"'"'\$2a\$14\$abc/def'"'"'
# HASHU_MINT_NAME=x
HASHU_MINT_NAME='"'"'My mine'"'"'" ]'
check "install: set_env refuses single quotes" eval '! ( set_env "$T/f" X "it'"'"'s" ) 2>/dev/null'

# write_env from the real .env.example, with Caddy's hashing stubbed out.
hash_password() { printf '%s' '$2a$14$stubbedhashstubbedhashstubbedhash'; }
mkdir -p "$T/d" && cp "$DEPLOY/.env.example" "$T/d/"
generated=$(HASHU_DOMAIN=mint.example.com HASHU_UPSTREAM=stratum+tcp://solo.ckpool.org:3333 \
    HASHU_MINT_CONTACT=email:ops@example.com OPERATOR_PASSWORD="" write_env "$T/d/.env")
envget() { sed -n "s/^$1='\(.*\)'$/\1/p" "$T/d/.env"; }
check "install: write_env fills the required values" eval '[ "$(envget HASHU_DOMAIN)" = mint.example.com ] && [ "$(envget HASHU_UPSTREAM)" = stratum+tcp://solo.ckpool.org:3333 ] && [ "$(envget HASHU_MINT_CONTACT)" = email:ops@example.com ]'
check "install: write_env generates distinct 32-byte secrets" eval '[ ${#generated} -ge 16 ] && p=$(envget PHOENIXD_PASSWORD) l=$(envget PHOENIXD_LIMITED_PASSWORD) o=$(envget OPS_DB_PASSWORD) && [[ "$p" =~ ^[0-9a-f]{64}$ ]] && [[ "$l" =~ ^[0-9a-f]{64}$ ]] && [[ "$o" =~ ^[0-9a-f]{64}$ ]] && [ "$p" != "$l" ]'
check "install: write_env stores the hash, not the password" eval '[ "$(envget OPERATOR_PASSWORD_HASH)" = "\$2a\$14\$stubbedhashstubbedhashstubbedhash" ] && ! grep -qF "$generated" "$T/d/.env"'
check "install: .env is private" eval '[ "$(stat -c %a "$T/d/.env")" = 600 ]'
check "install: each required key appears once" eval '[ "$(grep -c "^HASHU_DOMAIN=" "$T/d/.env")" -eq 1 ] && [ "$(grep -c "^OPERATOR_PASSWORD_HASH=" "$T/d/.env")" -eq 1 ]'

out=$(HASHU_NONINTERACTIVE=1 HASHU_DOMAIN="" bash -c 'HASHU_INSTALL_LIB=1 source "$1"; ask HASHU_DOMAIN q valid_domain hint' _ "$DEPLOY/install.sh" 2>&1); code=$?
check "install: missing answer without a terminal names the variable" eval '[ $code -eq 1 ] && [[ "$out" == *"HASHU_DOMAIN is required"* ]]'
out=$(HASHU_NONINTERACTIVE=1 HASHU_UPSTREAM=pool:3333 bash -c 'HASHU_INSTALL_LIB=1 source "$1"; ask HASHU_UPSTREAM q valid_upstream hint' _ "$DEPLOY/install.sh" 2>&1); code=$?
check "install: invalid preset answer fails" eval '[ $code -eq 1 ] && [[ "$out" == *"HASHU_UPSTREAM=pool:3333 is not valid"* ]]'
out=$(HASHU_NONINTERACTIVE=1 HASHU_DOMAIN=mint.example.com bash -c 'HASHU_INSTALL_LIB=1 source "$1"; ask HASHU_DOMAIN q valid_domain hint && echo "$HASHU_DOMAIN"' _ "$DEPLOY/install.sh" 2>&1); code=$?
check "install: preset answer is kept" eval '[ $code -eq 0 ] && [ "$out" = mint.example.com ]'

check "install: run from a checkout installs into that checkout" eval '[ ! -d "$DEPLOY/../.git" ] || [ "$HASHU_DIR" = "$(cd "$DEPLOY/.." && pwd)" ]'

out=$(bash "$DEPLOY/install.sh" --bogus 2>&1); code=$?
check "install: unknown option fails" eval '[ $code -eq 1 ] && [[ "$out" == *"unknown option"* ]]'

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
