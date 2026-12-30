#!/usr/bin/env bash
# deploy/backup.sh end to end in the image the `backup` service runs
# (postgres:16-alpine: BusyBox tar and sh, the packages the compose
# entrypoint adds), against a real Postgres: back up, restore, and a
# "Back up now" request. Only B2 is stubbed (rclone copies to a folder).
# Needs docker.
set -euo pipefail
DEPLOY=$(cd "$(dirname "$0")/.." && pwd)
IMAGE=postgres:16-alpine
# The packages the compose entrypoint installs, so the two can't drift.
PKGS=$(sed -n 's/.*apk add --no-cache \([a-z0-9 ]*\) >.*/\1/p' "$DEPLOY/docker-compose.yml")
[ -n "$PKGS" ] || { echo "no apk line in docker-compose.yml" >&2; exit 1; }

name=hashu-backup-test-$$
trap 'docker rm -f "$name" >/dev/null 2>&1 || true' EXIT
# BACKUP_TEST_DOCKER_ARGS: extra `docker run` options (a proxy, a CA).
# shellcheck disable=SC2086
docker run -d --name "$name" -e POSTGRES_PASSWORD=pw ${BACKUP_TEST_DOCKER_ARGS:-} \
  -v "$DEPLOY/backup.sh:/etc/hashu/backup.sh:ro" "$IMAGE" >/dev/null
for _ in $(seq 60); do
  docker exec "$name" pg_isready -q -U postgres 2>/dev/null && break
  sleep 1
done

docker exec -i -e PKGS="$PKGS" "$name" sh -eu <<'TEST'
apk add --no-cache $PKGS >/dev/null
export PGHOST=127.0.0.1 PGUSER=postgres PGPASSWORD=pw PGDATABASE=postgres
psql -q -c "CREATE TABLE miner_deliveries (miner TEXT, hashes NUMERIC); INSERT INTO miner_deliveries VALUES ('alice', 42)"

# The volumes, as the service mounts them.
mkdir -p /data/journals /phoenixd /env /bucket
sqlite3 /data/mint.sqlite "CREATE TABLE proofs (y TEXT); INSERT INTO proofs VALUES ('p1')"
echo seed >/data/seed
echo share >/data/journals/share-audit.jsonl
echo words >/phoenixd/seed.dat
echo conf >/phoenixd/phoenix.conf
echo log >/phoenixd/phoenix.log
echo log >/phoenixd/phoenix-1.log
sqlite3 /phoenixd/phoenix.mainnet.abc.db "CREATE TABLE channels (id TEXT); INSERT INTO channels VALUES ('c1')"
echo HASHU_DOMAIN=example.test >/env/.env

# B2 stubbed: b2:bucket/path is /bucket/path.
mkdir -p /stub
cat >/stub/rclone <<'STUB'
#!/bin/sh
map() { printf '%s' "$1" | sed 's|^b2:|/bucket/|'; }
[ -z "${RCLONE_FAIL:-}" ] || { echo "rclone: $RCLONE_FAIL" >&2; exit 1; }
case $1 in
  copyto) [ -e "$(map "$2")" ] || exit 3; mkdir -p "$(dirname "$(map "$3")")"; cp "$(map "$2")" "$(map "$3")" ;;
  delete | rmdirs) ;;
esac
STUB
chmod +x /stub/rclone
export PATH="/stub:$PATH" HASHU_BACKUP_DATA=/data HASHU_BACKUP_PHOENIXD=/phoenixd \
  HASHU_BACKUP_ENV=/env/.env HASHU_BACKUP_B2_KEY_ID=k HASHU_BACKUP_B2_APP_KEY=a \
  HASHU_BACKUP_B2_BUCKET=bkt HASHU_BACKUP_PASSPHRASE=pass HASHU_BACKUP_POLL=1
B=/etc/hashu/backup.sh

fail() { echo "FAIL: $*" >&2; exit 1; }
sh $B once || fail "once"
name=$(ls /bucket/bkt/hashu)
for f in ops.dump data.tar.gz phoenixd.tar.gz env; do
  [ -s "/bucket/bkt/hashu/$name/$f.enc" ] || fail "no $f.enc"
done
! grep -rq words /bucket || fail "phoenixd seed in the clear"
[ "$(psql -tA -c "SELECT ok FROM backups WHERE name = '$name'")" = t ] || fail "run not recorded"
[ "$(psql -tA -c "SELECT bytes > 0 FROM backups WHERE name = '$name'")" = t ] || fail "no size"
echo "ok   once: four encrypted files, recorded"

sh $B restore "$name" /r || fail "restore"
psql -q -c "CREATE DATABASE restored"
pg_restore -d restored --no-owner /r/ops.dump || fail "pg_restore"
[ "$(psql -d restored -tA -c "SELECT hashes FROM miner_deliveries WHERE miner = 'alice'")" = 42 ] || fail "ops rows"
mkdir -p /r/data /r/phoenixd
tar -C /r/data -xzf /r/data.tar.gz
tar -C /r/phoenixd -xzf /r/phoenixd.tar.gz
[ "$(sqlite3 /r/data/mint.sqlite "SELECT y FROM proofs")" = p1 ] || fail "mint.sqlite"
[ "$(cat /r/data/seed)" = seed ] || fail "mint seed"
[ "$(cat /r/data/journals/share-audit.jsonl)" = share ] || fail "journals"
[ "$(cat /r/phoenixd/seed.dat)" = words ] || fail "phoenixd seed"
[ "$(cat /r/phoenixd/phoenix.conf)" = conf ] || fail "phoenix.conf"
if [ -e /r/phoenixd/phoenix.log ] || [ -e /r/phoenixd/phoenix-1.log ]; then fail "phoenixd logs kept"; fi
[ "$(sqlite3 /r/phoenixd/phoenix.mainnet.abc.db "SELECT id FROM channels")" = c1 ] || fail "phoenixd channels"
cmp -s /r/env /env/.env || fail ".env"
echo "ok   restore: ops dump, data volume, phoenixd (no logs) and .env come back"

# Back up now: what POST /api/backup-now writes (the mine creates the
# table, as in hashu-cli/src/backups.rs), picked up by the loop.
psql -q -c "CREATE TABLE IF NOT EXISTS backup_requests (id BIGSERIAL PRIMARY KEY, requested_ms BIGINT NOT NULL, started_ms BIGINT)"
psql -q -c "INSERT INTO backup_requests (requested_ms) VALUES (1)"
# Backups are named to the second: within the first one's second the
# loop's run would reuse its name and replace its row, not add one.
sleep 1
sh $B >/tmp/loop.log 2>&1 &
loop=$!
for _ in $(seq 30); do
  [ "$(psql -tA -c "SELECT count(*) FROM backups")" -ge 2 ] && break
  sleep 1
done
kill "$loop" 2>/dev/null || true
[ "$(psql -tA -c "SELECT count(*) FROM backups WHERE ok")" -ge 2 ] || { cat /tmp/loop.log; fail "request not run"; }
[ "$(psql -tA -c "SELECT count(*) FROM backup_requests WHERE started_ms IS NULL")" = 0 ] || fail "request not taken"
echo "ok   back up now: the loop takes the request and backs up"

# A failed upload fails the run and is recorded with its error.
if RCLONE_FAIL="401 bad_auth_token" sh $B once >/dev/null 2>&1; then fail "failed upload passed"; fi
[ "$(psql -tA -c "SELECT error FROM backups ORDER BY finished_ms DESC, ok LIMIT 1")" = "rclone: 401 bad_auth_token" ] || fail "error not recorded"
echo "ok   failed upload: recorded with its error"
echo "all passed"
TEST
