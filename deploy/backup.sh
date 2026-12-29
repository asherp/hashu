#!/bin/sh
# Off-droplet backups: every night, the ops database (what miners are owed,
# their delivered hashes, offers, the dashboard feed) and the mine's data
# volume (CDK's mint.sqlite, the share log, journals, the mint seed),
# encrypted, to a Backblaze B2 bucket. Runs as the `backup` compose service
# (profile `backup`); see deploy/README.md "Off-droplet backups".
#
#   backup.sh          wait for HASHU_BACKUP_AT each day, back up, repeat
#   backup.sh once     back up now, then exit
#   backup.sh restore NAME DIR
#                      fetch and decrypt backup NAME (e.g. 20261229T090000Z)
#                      into DIR: ops.dump (pg_restore it) and data.tar.gz
#
# Environment (from deploy/.env):
#   HASHU_BACKUP_B2_KEY_ID, HASHU_BACKUP_B2_APP_KEY   B2 application key
#   HASHU_BACKUP_B2_BUCKET                            bucket name
#   HASHU_BACKUP_PASSPHRASE   encrypts every file before it leaves (the data
#                             volume holds the mint seed). Keep it off the
#                             droplet too: without it nothing restores.
#   HASHU_BACKUP_AT           UTC time of day, HH:MM (default 09:00)
#   HASHU_BACKUP_KEEP_DAYS    days kept in the bucket (default 30)
#   PGHOST, PGUSER, PGDATABASE, PGPASSWORD   the ops database
#   HASHU_BACKUP_DATA         the data volume, mounted read-only (/data)
#
# Each run is recorded in the ops database (table `backups`: when, size,
# error) for the dashboard and the operator app.
set -eu

DATA=${HASHU_BACKUP_DATA:-/data}
AT=${HASHU_BACKUP_AT:-09:00}
KEEP=${HASHU_BACKUP_KEEP_DAYS:-30}
WORK=${HASHU_BACKUP_WORK:-/tmp/hashu-backup}

log() { printf '%s backup: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*"; }
die() { log "$*" >&2; exit 1; }

require() {
  for v in HASHU_BACKUP_B2_KEY_ID HASHU_BACKUP_B2_APP_KEY HASHU_BACKUP_B2_BUCKET HASHU_BACKUP_PASSPHRASE; do
    eval "val=\${$v:-}"
    # shellcheck disable=SC2154 # set by the eval above
    [ -n "$val" ] || die "$v is not set (deploy/.env)"
  done
  case $AT in
    [0-2][0-9]:[0-5][0-9]) ;;
    *) die "HASHU_BACKUP_AT=$AT is not HH:MM" ;;
  esac
  case $KEEP in
    '' | *[!0-9]*) die "HASHU_BACKUP_KEEP_DAYS=$KEEP is not a whole number of days" ;;
  esac
  # rclone reads its B2 remote from the environment.
  export RCLONE_CONFIG_B2_TYPE=b2
  export RCLONE_CONFIG_B2_ACCOUNT="$HASHU_BACKUP_B2_KEY_ID"
  export RCLONE_CONFIG_B2_KEY="$HASHU_BACKUP_B2_APP_KEY"
}

remote() { printf 'b2:%s/hashu' "$HASHU_BACKUP_B2_BUCKET"; }

encrypt() { # in out
  openssl enc -aes-256-cbc -pbkdf2 -iter 200000 -salt -pass env:HASHU_BACKUP_PASSPHRASE -in "$1" -out "$2"
}
decrypt() { # in out
  openssl enc -d -aes-256-cbc -pbkdf2 -iter 200000 -pass env:HASHU_BACKUP_PASSPHRASE -in "$1" -out "$2"
}

# Seconds from now until the next HH:MM (UTC).
seconds_until() {
  now=$(date -u +%s)
  today=$(date -u +%Y-%m-%d)
  at=$(date -u -d "$today $1:00" +%s 2>/dev/null) || at=$(date -u -D '%Y-%m-%d %H:%M:%S' -d "$today $1:00" +%s)
  [ "$at" -gt "$now" ] || at=$((at + 86400))
  echo $((at - now))
}

# Back up as NAME. Run as its own process (`_run`) so any failed step
# stops it: `set -e` doesn't hold inside a function called from `||`.
backup_once() { # name
  name=$1
  dir="$WORK/$name"
  rm -rf "$WORK"
  mkdir -p "$dir/data"
  # Ops database: a consistent snapshot while hashu keeps writing.
  pg_dump --format=custom --no-owner --file "$dir/ops.dump"
  # Data volume: SQLite copied with its own backup API (safe while open),
  # everything else as is.
  for db in "$DATA"/*.sqlite; do
    [ -e "$db" ] || continue
    sqlite3 "$db" ".backup '$dir/data/$(basename "$db")'"
  done
  tar -C "$DATA" --exclude='*.sqlite' --exclude='*.sqlite-wal' --exclude='*.sqlite-shm' -cf "$dir/data.tar" .
  tar -C "$dir/data" -rf "$dir/data.tar" .
  gzip "$dir/data.tar"
  encrypt "$dir/ops.dump" "$dir/ops.dump.enc"
  encrypt "$dir/data.tar.gz" "$dir/data.tar.gz.enc"
  rclone copyto "$dir/ops.dump.enc" "$(remote)/$name/ops.dump.enc"
  rclone copyto "$dir/data.tar.gz.enc" "$(remote)/$name/data.tar.gz.enc"
  bytes=$(($(wc -c <"$dir/ops.dump.enc") + $(wc -c <"$dir/data.tar.gz.enc")))
  log "saved $name ($(du -k "$dir/ops.dump.enc" | cut -f1) KB ops, $(du -k "$dir/data.tar.gz.enc" | cut -f1) KB data)"
  rclone delete --min-age "${KEEP}d" "$(remote)"
  rclone rmdirs --leave-root "$(remote)"
  rm -rf "$WORK"
  echo "$bytes" >"$WORK.bytes"
}

now_ms() { echo "$(date -u +%s)000"; }

# Add a run to the ops database's `backups` table (hashu-cli/src/backups.rs
# reads it; keep the two schemas the same). A failure here is only logged.
record() { # name started_ms ok bytes error
  psql -X -q -v ON_ERROR_STOP=1 -v name="$1" -v started="$2" -v finished="$(now_ms)" \
    -v ok="$3" -v bytes="$4" -v err="$5" >/dev/null <<'SQL' || log "could not record $1 in the ops database"
SET client_min_messages = warning;
CREATE TABLE IF NOT EXISTS backups (
    name TEXT PRIMARY KEY,
    started_ms BIGINT NOT NULL,
    finished_ms BIGINT NOT NULL,
    ok BOOLEAN NOT NULL,
    bytes BIGINT,
    error TEXT
);
INSERT INTO backups VALUES (:'name', :'started', :'finished', :'ok',
    NULLIF(:'bytes', '')::BIGINT, NULLIF(:'err', ''))
ON CONFLICT (name) DO UPDATE SET finished_ms = EXCLUDED.finished_ms,
    ok = EXCLUDED.ok, bytes = EXCLUDED.bytes, error = EXCLUDED.error;
SQL
}

# One backup, recorded either way; fails if the backup did.
run_once() {
  name=$(date -u +%Y%m%dT%H%M%SZ)
  started=$(now_ms)
  errf="$WORK.err"
  rm -f "$errf" "$WORK.bytes"
  if /bin/sh "$0" _run "$name" 2>"$errf"; then
    cat "$errf" >&2
    record "$name" "$started" true "$(cat "$WORK.bytes" 2>/dev/null)" ""
    rm -f "$errf" "$WORK.bytes"
  else
    cat "$errf" >&2
    err=$(grep -v '^[[:space:]]*$' "$errf" | tail -n 1 | cut -c1-300)
    record "$name" "$started" false "" "${err:-backup failed}"
    rm -rf "$WORK" "$errf"
    return 1
  fi
}

restore() { # name dir
  if [ -z "${1:-}" ] || [ -z "${2:-}" ]; then
    die "usage: backup.sh restore NAME DIR"
  fi
  mkdir -p "$2"
  for f in ops.dump data.tar.gz; do
    rclone copyto "$(remote)/$1/$f.enc" "$2/$f.enc"
    decrypt "$2/$f.enc" "$2/$f"
    rm -f "$2/$f.enc"
  done
  log "restored $1 into $2: pg_restore ops.dump, untar data.tar.gz"
}

main() {
  require
  case ${1:-loop} in
    once) run_once ;;
    _run) backup_once "$2" ;;
    restore) restore "${2:-}" "${3:-}" ;;
    loop)
      while :; do
        wait=$(seconds_until "$AT")
        log "next backup at $AT UTC, in ${wait}s"
        sleep "$wait"
        # A failed night is logged and tried again the next.
        run_once || log "backup failed; next try tomorrow"
      done
      ;;
    *) die "unknown command: $1" ;;
  esac
}

[ -n "${HASHU_BACKUP_LIB:-}" ] || main "$@"
