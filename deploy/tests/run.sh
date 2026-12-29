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
    STOPPED="" STUCK="" LAZY="" ACTIVE=0 FAIL="" HASHU_DEPLOY_POLL=1 HASHU_DEPLOY_HEALTH_WAIT=0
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
check "deploy: wallet-only restarts caddy alone, without waiting" eval '[ $CODE -eq 0 ] && called "compose up -d --no-build --no-deps --force-recreate caddy" && ! called_like "exec -T" && ! called_like "^run "'

setup; NEW_IMAGES=hashu run_deploy
check "deploy: new mint image backs up, then restarts hashu only" eval '[ $CODE -eq 0 ] && called "compose stop hashu" && called "compose up -d --no-build --no-deps --force-recreate hashu" && ls "$T/deploy/backups"/hashu_data-*-0123456789ab.tgz >/dev/null'
check "deploy: backup stops hashu before archiving and starts it after" eval '[ "$(grep -n "stop hashu" "$CALLS" | cut -d: -f1)" -lt "$(grep -n "^run " "$CALLS" | cut -d: -f1)" ] && [ "$(grep -n "^run " "$CALLS" | cut -d: -f1)" -lt "$(grep -n "^compose up" "$CALLS" | cut -d: -f1)" ]'
check "deploy: backup is private" eval '[ "$(stat -c %a "$T/deploy/backups")" = 700 ] && [ "$(stat -c %a "$T/deploy/backups"/hashu_data-*.tgz)" = 600 ]'

setup; NEW_IMAGES=hashu ACTIVE=2 run_deploy --wait 0
check "deploy: open redemptions defer the deploy (exit 75)" eval '[ $CODE -eq 75 ] && [[ "$OUT" == *"or --force)" ]] && ! called_like "^compose up" && ! called "compose stop hashu"'

setup; NEW_IMAGES=hashu ACTIVE=2 run_deploy --wait 2
check "deploy: waits, then gives up" eval '[ $CODE -eq 75 ] && [ "$(grep -c "exec -T" "$CALLS")" -ge 2 ]'

setup; NEW_IMAGES=hashu ACTIVE=2 run_deploy --force
check "deploy: --force deploys with redemptions open" eval '[ $CODE -eq 0 ] && called "compose up -d --no-build --no-deps --force-recreate hashu"'

setup; NEW_IMAGES=hashu ACTIVE=4 run_deploy --force
check "deploy: --force logs the redemptions it restarts over and finds them again" eval '[ $CODE -eq 0 ] && [[ "$OUT" == *"restarting over 4 open redemption(s)"* ]] && [[ "$OUT" == *"answering with 4 open redemption(s), as before"* ]]'

setup; NEW_IMAGES=hashu ACTIVE=4 ACTIVE_AFTER=1 run_deploy --force
check "deploy: fewer redemptions after the restart fails loudly" eval '[ $CODE -eq 1 ] && [[ "$OUT" == *"REDEMPTIONS LOST?"*"4 open redemption(s) before the restart and 1 after"* ]]'

setup; NEW_IMAGES=caddy ACTIVE=4 run_deploy --force
check "deploy: wallet-only --force neither logs nor checks redemptions" eval '[ $CODE -eq 0 ] && [[ "$OUT" != *"restarting over"* ]] && ! called_like "exec -T"'

setup; NEW_IMAGES=relay ACTIVE=1 run_deploy --wait 0
check "deploy: a new relay also waits (miners reconnect)" eval '[ $CODE -eq 75 ]'

setup; NEW_CONFIG=phoenixd run_deploy
check "deploy: changed compose definition counts, no backup without hashu" eval '[ $CODE -eq 0 ] && called "compose up -d --no-build --no-deps --force-recreate phoenixd" && ! called_like "^run "'

setup; STOPPED=hashu NEW_IMAGES=hashu ACTIVE="" run_deploy
check "deploy: hashu down: deploys without waiting or backup, then fails the health check" eval '[ $CODE -eq 1 ] && called "compose up -d --no-build --no-deps --force-recreate hashu" && ! called "compose stop hashu" && [[ "$OUT" == *"did not answer"* ]]'

# postgres:16-alpine moved to a newer image: compose alone kept the old
# container, so every timer run logged "deployed: ops-db" and changed nothing.
setup; NEW_IMAGES=ops-db LAZY=ops-db run_deploy
check "deploy: a moved tag (ops-db) is recreated, not just upped" eval '[ $CODE -eq 0 ] && called "compose up -d --no-build --no-deps --force-recreate ops-db" && [[ "$OUT" == *"deployed: ops-db"* ]]'
printf '%s\n' "compose up -d --no-build --no-deps --force-recreate ops-db" >"$CALLS"
NEW_IMAGES=ops-db LAZY=ops-db run_deploy
check "deploy: the next run finds ops-db up to date" eval '[ $CODE -eq 0 ] && [[ "$OUT" == *"already up to date"* ]] && [ "$(grep -c "^compose up" "$CALLS")" -eq 1 ]'

setup; NEW_IMAGES="ops-db caddy" STUCK=ops-db run_deploy
check "deploy: a service still on its old image after up fails, not \"deployed\"" eval '[ $CODE -eq 1 ] && [[ "$OUT" == *"still out of date after recreating: ops-db"* ]] && [[ "$OUT" != *"deployed:"* ]]'

setup; STOPPED=caddy run_deploy
check "deploy: a stopped service is started and counts as deployed" eval '[ $CODE -eq 0 ] && called "compose up -d --no-build --no-deps --force-recreate caddy" && [[ "$OUT" == *"deployed: caddy"* ]]'

setup; NEW_IMAGES="hashu caddy" run_deploy --dry-run
check "deploy: --dry-run changes nothing" eval '[ $CODE -eq 0 ] && [[ "$OUT" == *"would run: docker compose up -d --no-build --no-deps --force-recreate hashu caddy"* ]] && ! called_like "^compose up" && ! called_like "^run "'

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

# ------------------------------------------------------------ ssh-deploy.sh

# A scratch dir with ssh-deploy.sh next to a deploy.sh that prints its args.
S=$(mktemp -d)
cp "$DEPLOY/ssh-deploy.sh" "$S/"
printf '#!/bin/sh\necho "args:$*"\n' >"$S/deploy.sh"
chmod +x "$S/deploy.sh"
ssh_deploy() { OUT=$(SSH_ORIGINAL_COMMAND="$1" "$S/ssh-deploy.sh" 2>&1); CODE=$?; }

ssh_deploy "/opt/hashu/deploy/deploy.sh --git --wait 1800"
check "ssh-deploy: passes deploy.sh's options through" eval '[ $CODE -eq 0 ] && [ "$OUT" = "args:--git --wait 1800" ]'
ssh_deploy "/somewhere/else/deploy.sh --git --wait 1800 --force"
check "ssh-deploy: runs its own deploy.sh whatever path is named" eval '[ $CODE -eq 0 ] && [ "$OUT" = "args:--git --wait 1800 --force" ]'
ssh_deploy ""
check "ssh-deploy: no command runs a plain deploy" eval '[ $CODE -eq 0 ] && [ "$OUT" = "args:" ]'
for bad in "bash" "deploy.sh --git; rm -rf /" "deploy.sh --wait now" "deploy.sh --wait" "cat /root/hashu/deploy/.env" "deploy.sh --no-backup"; do
  ssh_deploy "$bad"
  check "ssh-deploy: refuses '$bad'" eval '[ $CODE -eq 2 ] && [[ "$OUT" != *args:* ]]'
done

# ------------------------------------------- unattended deploys use --force

check "workflow: the automatic path deploys with --force" eval 'grep -q "deploy/deploy.sh --git --force\"" "$DEPLOY/../.github/workflows/deploy.yml" && ! grep -q -- "--wait" "$DEPLOY/../.github/workflows/deploy.yml"'
unit=$(HASHU_INSTALL_LIB=1 HASHU_DIR=/srv/hashu bash -c 'source "$1"; deploy_service_unit' _ "$DEPLOY/install.sh")
check "install: the timer runs deploy.sh --git --force" eval '[[ "$unit" == *"ExecStart=/srv/hashu/deploy/deploy.sh --git --force"* ]] && [[ "$unit" == *"SuccessExitStatus=75"* ]]'

# --------------------------------------------- install.sh on an existing mine

# main() against a checkout that already has a .env: stubs for id (root),
# git, docker and deploy.sh; deploy.sh's exit code comes from DEPLOY_CODE.
existing_install() {
  I=$(mktemp -d)
  mkdir -p "$I/repo/.git" "$I/repo/deploy" "$I/bin"
  printf 'HASHU_DOMAIN=mint.example.invalid\nOPERATOR_USER=op\n' >"$I/repo/deploy/.env"
  printf '#!/bin/sh\necho deploy.sh "$@" >>"$CALLS"\nexit "${DEPLOY_CODE:-0}"\n' >"$I/repo/deploy/deploy.sh"
  printf '#!/bin/sh\necho 0\n' >"$I/bin/id"
  printf '#!/bin/sh\necho git "$@" >>"$CALLS"\n' >"$I/bin/git"
  printf '#!/bin/sh\necho docker "$@" >>"$CALLS"\n' >"$I/bin/docker"
  chmod +x "$I/repo/deploy/deploy.sh" "$I/bin/"*
  CALLS=$I/calls; : >"$CALLS"
  OUT=$(PATH="$I/bin:$PATH" HASHU_DIR="$I/repo" CALLS="$CALLS" DEPLOY_CODE="$1" \
    bash "$DEPLOY/install.sh" --no-swap 2>&1)
  CODE=$?
}
existing_install 0
check "install: existing mine is updated through deploy.sh, not a bare up" eval '[ $CODE -eq 0 ] && grep -qx "deploy.sh --force" "$CALLS" && ! grep -q "compose up" "$CALLS" && ! grep -q "compose pull" "$CALLS" && [[ "$OUT" == *"keeping the existing"* ]] && [[ "$OUT" == *"user: op"* ]]'
existing_install 75
check "install: a deploy already running leaves the update for later, not a failure" eval '[ $CODE -eq 0 ] && [[ "$OUT" == *"another deploy is running"* ]]'
existing_install 1
check "install: a failed deploy fails the install" eval '[ $CODE -eq 1 ] && [[ "$OUT" == *"deploy.sh failed"* ]]'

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

# ---- backup.sh, with pg_dump, sqlite3 and rclone stubbed -------------
B=$(mktemp -d)
mkdir -p "$B/bin" "$B/data" "$B/bucket"
cat >"$B/bin/pg_dump" <<'STUB'
#!/bin/sh
while [ $# -gt 0 ]; do [ "$1" = --file ] && { shift; echo "ops rows" >"$1"; }; shift; done
STUB
cat >"$B/bin/sqlite3" <<'STUB'
#!/bin/sh
to=$(printf '%s' "$2" | sed "s/^.backup '\(.*\)'$/\1/"); cp "$1" "$to"
STUB
cat >"$B/bin/rclone" <<'STUB'
#!/bin/sh
# b2:bucket/path -> $BUCKET_DIR/bucket/path
map() { printf '%s' "$1" | sed "s|^b2:|$BUCKET_DIR/|"; }
[ -z "${RCLONE_FAIL:-}" ] || { echo "rclone: $RCLONE_FAIL" >&2; exit 1; }
case $1 in
  copyto) mkdir -p "$(dirname "$(map "$3")")"; cp "$(map "$2")" "$(map "$3")" ;;
  delete) echo "delete $*" >>"$BUCKET_DIR/calls" ;;
  rmdirs) ;;
esac
STUB
cat >"$B/bin/psql" <<'STUB'
#!/bin/sh
# Keeps each run's -v values, one line per run: name=… ok=… bytes=… err=…
# With -t it is take_request: prints PSQL_TAKE (the ids it took).
case " $* " in *" -t "*) cat >/dev/null; [ -z "${PSQL_FAIL:-}" ] || exit 2; [ -z "${PSQL_TAKE:-}" ] || echo "$PSQL_TAKE"; exit 0 ;; esac
line=""
while [ $# -gt 0 ]; do [ "$1" = -v ] && { shift; line="$line $1"; }; shift; done
cat >/dev/null
[ -z "${PSQL_FAIL:-}" ] || exit 2
echo "$line" >>"$BUCKET_DIR/runs"
STUB
chmod +x "$B/bin/"*
echo seed >"$B/data/seed"
echo share >"$B/data/share-audit.jsonl"
echo db >"$B/data/mint.sqlite"
mkdir -p "$B/phoenixd"
echo words >"$B/phoenixd/seed.dat"
echo chans >"$B/phoenixd/phoenix.mainnet.abc.db"
echo log >"$B/phoenixd/phoenix.log"
echo "HASHU_DOMAIN=x" >"$B/env"
export BUCKET_DIR="$B/bucket"
bk() { PATH="$B/bin:$PATH" HASHU_BACKUP_DATA="$B/data" HASHU_BACKUP_WORK="$B/work" \
  HASHU_BACKUP_PHOENIXD="$B/phoenixd" HASHU_BACKUP_ENV="$B/env" \
  HASHU_BACKUP_B2_KEY_ID=k HASHU_BACKUP_B2_APP_KEY=a HASHU_BACKUP_B2_BUCKET=bkt \
  HASHU_BACKUP_PASSPHRASE=pass "$@"; }
out=$(bk sh "$DEPLOY/backup.sh" once 2>&1); code=$?
bname=$(find "$B/bucket/bkt/hashu" -mindepth 1 -maxdepth 1 -printf "%f\n" 2>/dev/null | head -1)
check "backup: once saves the ops dump and the data volume, encrypted" eval '[ $code -eq 0 ] && [ -s "$B/bucket/bkt/hashu/$bname/ops.dump.enc" ] && [ -s "$B/bucket/bkt/hashu/$bname/data.tar.gz.enc" ] && ! grep -q seed "$B/bucket/bkt/hashu/$bname/data.tar.gz.enc"'
check "backup: old backups are pruned after the kept days" eval 'grep -q "delete --min-age 30d b2:bkt/hashu" "$B/bucket/calls"'
check "backup: work files are removed" eval '[ ! -e "$B/work" ] && [ ! -e "$B/work.err" ] && [ ! -e "$B/work.bytes" ]'
check "backup: a good run is recorded with its size" eval 'grep -q "name=$bname .*ok=true bytes=[1-9][0-9]* err=$" "$B/bucket/runs"'
out=$(bk env RCLONE_FAIL="401 unauthorized" sh "$DEPLOY/backup.sh" once 2>&1); code=$?
check "backup: a failed run fails, says why, and is recorded with the error" eval '[ $code -eq 1 ] && [[ "$out" == *"401 unauthorized"* ]] && tail -n 1 "$B/bucket/runs" | grep -q "ok=false bytes= err=rclone: 401 unauthorized" && [ ! -e "$B/work" ]'
out=$(bk env PSQL_FAIL=1 sh "$DEPLOY/backup.sh" once 2>&1); code=$?
check "backup: a run the database can't record still backs up" eval '[ $code -eq 0 ] && [[ "$out" == *"could not record"* ]]'
out=$(bk sh "$DEPLOY/backup.sh" restore "$bname" "$B/restored" 2>&1); code=$?
check "backup: restore decrypts what was saved" eval '[ $code -eq 0 ] && [ "$(cat "$B/restored/ops.dump")" = "ops rows" ] && tar -xzOf "$B/restored/data.tar.gz" ./seed | grep -qx seed && tar -xzOf "$B/restored/data.tar.gz" ./mint.sqlite | grep -qx db'
check "backup: phoenixd's seed and database (not its logs) and .env come back too" eval 'tar -xzOf "$B/restored/phoenixd.tar.gz" ./seed.dat | grep -qx words && tar -xzOf "$B/restored/phoenixd.tar.gz" ./phoenix.mainnet.abc.db | grep -qx chans && grep -qx HASHU_DOMAIN=x "$B/restored/env" && ! tar -tzf "$B/restored/phoenixd.tar.gz" | grep -q log && ! grep -rq words "$B/bucket/bkt"'
out=$(bk env HASHU_BACKUP_PASSPHRASE=wrong sh "$DEPLOY/backup.sh" restore "$bname" "$B/bad" 2>&1); code=$?
check "backup: a wrong passphrase restores nothing" eval '[ $code -ne 0 ]'
out=$(bk env HASHU_BACKUP_PASSPHRASE= sh "$DEPLOY/backup.sh" once 2>&1); code=$?
check "backup: a missing setting fails and names it" eval '[ $code -eq 1 ] && [[ "$out" == *"HASHU_BACKUP_PASSPHRASE is not set"* ]]'
out=$(bk env HASHU_BACKUP_AT=9am sh "$DEPLOY/backup.sh" once 2>&1); code=$?
check "backup: a bad time fails" eval '[ $code -eq 1 ] && [[ "$out" == *"not HH:MM"* ]]'
out=$(bk env HASHU_BACKUP_KEEP_DAYS=x sh "$DEPLOY/backup.sh" once 2>&1); code=$?
check "backup: bad kept days fail" eval '[ $code -eq 1 ] && [[ "$out" == *"whole number"* ]]'
out=$(bk sh "$DEPLOY/backup.sh" restore 2>&1); code=$?
check "backup: restore needs a name and a folder" eval '[ $code -eq 1 ] && [[ "$out" == *usage* ]]'
out=$(bk sh "$DEPLOY/backup.sh" bogus 2>&1); code=$?
check "backup: unknown command fails" eval '[ $code -eq 1 ] && [[ "$out" == *"unknown command"* ]]'
take() { PATH="$B/bin:$PATH" HASHU_BACKUP_LIB=1 sh -c '. "$1"; take_request' _ "$DEPLOY/backup.sh"; }
check "backup: a waiting \"back up now\" is taken" eval 'PSQL_TAKE=7 take'
check "backup: no request, nothing to take" eval '! take'
check "backup: an unreachable database takes nothing" eval '! PSQL_FAIL=1 PSQL_TAKE=7 take'
before=$(wc -l <"$B/bucket/runs")
bk env PSQL_TAKE=7 HASHU_BACKUP_POLL=1 sh "$DEPLOY/backup.sh" >/dev/null 2>&1 & loop=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do [ "$(wc -l <"$B/bucket/runs")" -gt "$before" ] && break; sleep 0.5; done
kill "$loop" 2>/dev/null; wait "$loop" 2>/dev/null
check "backup: the nightly loop backs up when asked" eval '[ "$(wc -l <"$B/bucket/runs")" -gt "$before" ]'
s=$(HASHU_BACKUP_LIB=1 sh -c '. "$1"; seconds_until 00:00' _ "$DEPLOY/backup.sh")
check "backup: the next run is within a day" eval '[ "$s" -gt 0 ] && [ "$s" -le 86400 ]'
rm -rf "$B"

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
