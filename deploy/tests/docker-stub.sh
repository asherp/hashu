#!/usr/bin/env bash
# Fake `docker` for deploy/tests/run.sh. Logs each call to $CALLS and
# answers from the scenario in the environment:
#   SERVICES     services compose lists (space separated)
#   NEW_IMAGES   services whose tag now names a newer image than runs
#   NEW_CONFIG   services whose compose definition changed
#   STOPPED      services with no running container
#   ACTIVE       active_redemptions the mine reports ("" = unreachable)
#   FAIL         a call (e.g. "pull", "backup", "config") that fails
printf '%s\n' "$*" >>"$CALLS"
has() { case " $1 " in *" $2 "*) return 0 ;; esac; return 1; }

if [ "$1" = compose ]; then
  shift
  case "$1 ${2:-}" in
    "config --quiet") has "$FAIL" config && { echo "required variable HASHU_UPSTREAM is missing a value" >&2; exit 1; }; exit 0 ;;
    "config --services") for s in $SERVICES; do echo "$s"; done; exit 0 ;;
    "config --hash")
      if has "$NEW_CONFIG" "$3"; then echo "$3 newhash-$3"; else echo "$3 hash-$3"; fi; exit 0 ;;
    "pull --quiet") has "$FAIL" pull && exit 1; exit 0 ;;
    "ps -q") has "$STOPPED" "$3" || echo "cid-$3"; exit 0 ;;
    "exec -T")
      active=${ACTIVE:-}
      # ACTIVE_AFTER: what the mint reports once `compose up` has run.
      if [ -n "${ACTIVE_AFTER+x}" ] && grep -q '^compose up' "$CALLS"; then active=$ACTIVE_AFTER; fi
      [ -n "$active" ] || exit 1
      printf '{"active_redemptions": %s, "redemptions": []}\n' "$active"; exit 0 ;;
    "stop hashu"|"start hashu"|"up -d") exit 0 ;;
  esac
  echo "docker-stub: unexpected compose call: $*" >&2; exit 3
fi

case "$1" in
  inspect)
    fmt=$3 svc=${4#cid-}
    case "$fmt" in
      *Mounts*) echo "hashu_hashu_data" ;;
      *config-hash*) echo "sha256:old-$svc ref-$svc hash-$svc" ;;
      *) echo "sha256:0123456789abcdef-$svc" ;;
    esac
    exit 0 ;;
  image)
    case "$2" in
      inspect) svc=${5#ref-}; if has "$NEW_IMAGES" "$svc"; then echo "sha256:new-$svc"; else echo "sha256:old-$svc"; fi; exit 0 ;;
      prune) exit 0 ;;
    esac ;;
  run)
    has "$FAIL" backup && exit 1
    # docker run --rm -v VOL:/data:ro -v DIR:/backup IMAGE tar czf /backup/NAME -C /data .
    dir=${6%:/backup}
    name=${10#/backup/}
    echo archive >"$dir/$name"
    exit 0 ;;
esac
echo "docker-stub: unexpected call: $*" >&2
exit 3
