#!/usr/bin/env bash
# Guarded deploy of the CI-published images on a running Hashu mine.
#
#   deploy/deploy.sh [--git] [--wait SECS] [--force] [--no-backup] [--dry-run]
#
# 1. Checks .env (compose names any missing required variable).
# 2. With --git, fast-forwards this checkout first (compose file changes).
# 3. Pulls the images and works out which running services changed (a new
#    image, or a changed compose definition). Nothing changed: exit 0.
# 4. If anything besides caddy (the wallet) or the MDK demo changed and
#    redemptions are open: with --force (what the timer and the GitHub
#    workflow use), restarts over them and logs how many. Each resumes from
#    the ledger (redemptions.jsonl) and the relay holds its rigs, so it
#    loses a few seconds of delivery. Without --force, waits until none is
#    open, up to --wait seconds (default 3600), then exits 75 unchanged.
# 5. If `hashu` changed, stops it and archives its data volume (mint seed,
#    cdk database, redemption journal) to deploy/backups/ before the new
#    image can migrate the database. Keeps the newest $HASHU_BACKUP_KEEP (10).
# 6. Recreates only the changed services (`up -d --no-build --no-deps
#    --force-recreate`), so a wallet-only release restarts caddy alone and
#    miners stay on the relay, and a moved tag (postgres:16-alpine) really
#    gets its new image. Checks each now runs its tag's image (exit 1 if
#    not), then waits for the mint to answer again and checks that it
#    reports as many open redemptions as before the restart (exit 1 if not).
#
# Exit codes: 0 deployed or already up to date, 1 failed, 2 bad usage,
# 75 not deployed yet (open redemptions without --force, or another
# deploy is running).
#
# Environment: HASHU_BACKUP_DIR (default deploy/backups), HASHU_BACKUP_KEEP
# (10), HASHU_BACKUP_IMAGE (alpine:3), HASHU_DEPLOY_POLL (30 s between
# status checks), HASHU_DEPLOY_HEALTH_WAIT (300 s for the new mint).
set -euo pipefail

DEPLOY_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BACKUP_DIR=${HASHU_BACKUP_DIR:-$DEPLOY_DIR/backups}
BACKUP_KEEP=${HASHU_BACKUP_KEEP:-10}
BACKUP_IMAGE=${HASHU_BACKUP_IMAGE:-alpine:3}
POLL=${HASHU_DEPLOY_POLL:-30}
HEALTH_WAIT=${HASHU_DEPLOY_HEALTH_WAIT:-300}

# Services whose restart touches no mint state, no miner and no redemption.
NO_WAIT_SERVICES=" caddy mdk mdk-hashu "

git_pull=false wait_secs=3600 force=false backup=true dry_run=false

log() { printf 'deploy: %s\n' "$*"; }
die() { printf 'deploy: %s\n' "$1" >&2; exit "${2:-1}"; }

usage() {
  sed -n '2,/^set -euo/{/^set -euo/d;s/^# \{0,1\}//;p}' "${BASH_SOURCE[0]}"
}

while [ $# -gt 0 ]; do
  case "$1" in
    --git) git_pull=true ;;
    --wait)
      [ $# -ge 2 ] || die "--wait needs a number of seconds" 2
      case "$2" in ''|*[!0-9]*) die "--wait needs a number of seconds (got '$2')" 2 ;; esac
      wait_secs=$2; shift ;;
    --force) force=true ;;
    --no-backup) backup=false ;;
    --dry-run) dry_run=true ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown option: $1 (see --help)" 2 ;;
  esac
  shift
done

cd "$DEPLOY_DIR"
compose() { docker compose "$@"; }

[ -f .env ] || die "no $DEPLOY_DIR/.env: run deploy/install.sh, or copy .env.example to .env and fill it in"

# One deploy at a time (a CI run and a manual one, say).
if command -v flock >/dev/null 2>&1; then
  exec 9>"$DEPLOY_DIR/.deploy.lock"
  flock -n 9 || die "another deploy is running" 75
fi

if $git_pull; then
  log "updating the checkout"
  git -C "$DEPLOY_DIR/.." pull --ff-only --quiet || die "git pull --ff-only failed: resolve local changes in $(cd .. && pwd) first"
fi

# Required variables: compose's ${VAR:?} names the first one missing.
compose config --quiet || die "the compose configuration is invalid (above)"

log "pulling images"
compose pull --quiet || die "docker compose pull failed"

# Which services are out of date? A service is when it has no running
# container, its container runs another image than the one its tag now
# names, or its compose definition (config hash) changed. Compose's own
# check is narrower (a tag that moved to a newer image, as postgres:16-alpine
# does, can leave its container "up to date" to compose), so the services
# found here are recreated with --force-recreate and checked again after.
out_of_date() {
  local svc=$1 cid running ref old_hash new_hash current
  cid=$(compose ps -q "$svc" 2>/dev/null | head -n1)
  [ -n "$cid" ] || return 0
  read -r running ref old_hash < <(docker inspect -f \
    '{{.Image}} {{.Config.Image}} {{index .Config.Labels "com.docker.compose.config-hash"}}' "$cid")
  new_hash=$(compose config --hash "$svc" | awk '{print $2}')
  current=$(docker image inspect -f '{{.Id}}' "$ref" 2>/dev/null || true)
  [ "$running" != "$current" ] || [ "$old_hash" != "$new_hash" ]
}

changed=()
while IFS= read -r svc; do
  [ -n "$svc" ] || continue
  if out_of_date "$svc"; then changed+=("$svc"); fi
done < <(compose config --services)

if [ ${#changed[@]} -eq 0 ]; then
  log "already up to date"
  exit 0
fi
log "changed: ${changed[*]}"

needs_wait=false hashu_changed=false
for svc in "${changed[@]}"; do
  case "$NO_WAIT_SERVICES" in *" $svc "*) ;; *) needs_wait=true ;; esac
  [ "$svc" = hashu ] && hashu_changed=true
done

if $dry_run; then
  if $needs_wait; then
    if $force; then log "would restart over any open redemptions"; else log "would wait for open redemptions to finish"; fi
  fi
  $hashu_changed && $backup && log "would back up the hashu data volume"
  log "would run: docker compose up -d --no-build --no-deps --force-recreate ${changed[*]}"
  exit 0
fi

# The control API's status, read from inside the compose network through
# the caddy container (busybox wget), so neither DNS nor TLS is involved.
status_json() {
  compose exec -T caddy wget -qO- -T 5 http://hashu:3334/status 2>/dev/null
}
active_redemptions() {
  status_json | tr -d ' \n' | sed -n 's/.*"active_redemptions":\([0-9][0-9]*\).*/\1/p'
}

if $needs_wait && ! $force; then
  waited=0
  while :; do
    active=$(active_redemptions || true)
    if [ -z "$active" ]; then
      log "mine status unavailable (hashu not running?): deploying anyway"
      break
    fi
    [ "$active" -eq 0 ] && break
    if [ "$waited" -ge "$wait_secs" ]; then
      die "$active redemption(s) still open after ${waited}s: not deploying (rerun later, or --force)" 75
    fi
    log "$active redemption(s) open; checking again in ${POLL}s"
    sleep "$POLL"
    waited=$((waited + POLL))
  done
fi

# Open redemptions just before the restart: logged, and compared with what
# the new mint reports once it answers (each must come back from the ledger).
before=""
if $hashu_changed; then
  before=$(active_redemptions || true)
fi
if $needs_wait; then
  open_now=${before:-$(active_redemptions || true)}
  if [ -n "$open_now" ] && [ "$open_now" -gt 0 ]; then
    log "restarting over $open_now open redemption(s); they resume from the ledger"
  fi
fi

if $hashu_changed && $backup; then
  cid=$(compose ps -q hashu 2>/dev/null | head -n1)
  if [ -n "$cid" ]; then
    volume=$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/data"}}{{.Name}}{{end}}{{end}}' "$cid")
    [ -n "$volume" ] || die "could not find the hashu container's /data volume"
    old_image=$(docker inspect -f '{{.Image}}' "$cid" | sed 's/^sha256://' | cut -c1-12)
    # Stop the mint so the archive is a consistent copy of its databases.
    log "stopping hashu to back up $volume"
    compose stop hashu >/dev/null
    umask 077
    mkdir -p "$BACKUP_DIR"
    chmod 700 "$BACKUP_DIR"
    name="hashu_data-$(date -u +%Y%m%dT%H%M%SZ)-$old_image.tgz"
    if ! docker run --rm -v "$volume":/data:ro -v "$BACKUP_DIR":/backup "$BACKUP_IMAGE" \
        tar czf "/backup/$name" -C /data .; then
      compose start hashu >/dev/null || true
      die "backup of $volume failed; restarted the old hashu, nothing deployed"
    fi
    chmod 600 "$BACKUP_DIR/$name"
    log "backed up to $BACKUP_DIR/$name"
    # Keep the newest $BACKUP_KEEP archives (names sort by time).
    for old in "$BACKUP_DIR"/hashu_data-*.tgz; do printf '%s\n' "$old"; done \
      | sort -r | tail -n +$((BACKUP_KEEP + 1)) \
      | while IFS= read -r old; do rm -f -- "$old"; done
  fi
fi

log "starting ${changed[*]}"
compose up -d --no-build --no-deps --force-recreate "${changed[@]}"

# Every service recreated must now run its tag's image and definition;
# otherwise the next run would find (and "deploy") it again.
stale=()
for svc in "${changed[@]}"; do
  if out_of_date "$svc"; then stale+=("$svc"); fi
done
if [ ${#stale[@]} -gt 0 ]; then
  die "still out of date after recreating: ${stale[*]} (see 'docker compose ps' and 'docker compose logs ${stale[*]}')"
fi

if $hashu_changed; then
  waited=0
  until [ -n "$(active_redemptions || true)" ]; do
    if [ "$waited" -ge "$HEALTH_WAIT" ]; then
      die "hashu did not answer within ${HEALTH_WAIT}s: see 'docker compose logs hashu'. The data from before is in $BACKUP_DIR; pin the previous build with HASHU_IMAGE_TAG=sha-<commit> in .env"
    fi
    sleep 5
    waited=$((waited + 5))
  done
  after=$(active_redemptions || true)
  if [ -n "$before" ] && [ "$after" != "$before" ]; then
    die "REDEMPTIONS LOST? the mint reported $before open redemption(s) before the restart and ${after:-none} after. Check 'docker compose logs hashu' (ledger replay) and redemptions.jsonl; the data from before is in $BACKUP_DIR"
  fi
  log "hashu is answering${before:+ with $after open redemption(s), as before}"
fi

# Old image layers add up on a small disk; tagged images (and so
# HASHU_IMAGE_TAG rollbacks) are kept.
docker image prune -f >/dev/null 2>&1 || true
log "deployed: ${changed[*]}"
