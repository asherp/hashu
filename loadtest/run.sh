#!/usr/bin/env bash
# Start a local Hashu mine as the live one runs (epochs on, fixed price,
# fake Lightning), then load it with loadtest/load.mjs. Never point this at
# a live mine: it buys and redeems thousands of vouchers.
#   loadtest/run.sh [path/to/hashu] [scenario ...]
# MINE_CPUS (e.g. "0") pins the mine to those CPUs with taskset, to compare
# with a smaller machine; the load generator then runs on the other CPUs.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
bin="${1:-$here/../target/release/hashu}"
shift || true
# DATA_DIR puts the mine's state (SQLite, journals) elsewhere, e.g. on tmpfs
# to see how much of a write path is disk.
work="$(mktemp -d ${DATA_DIR:+-p "$DATA_DIR"})"
port="${MINT_PORT:-8088}"
control="${CONTROL_PORT:-3334}"
stratum="${STRATUM_PORT:-3333}"
pool="${POOL_PORT:-3340}"
tip="${CHAIN_TIP_PORT:-3350}"
pids=()
cleanup() { kill "${pids[@]}" 2>/dev/null || true; }
trap cleanup EXIT

# Thousands of miner sockets, each with an upstream socket in the mine.
ulimit -n "${FD_LIMIT:-65536}" 2>/dev/null || ulimit -n "$(ulimit -Hn)"

pin_mine=() pin_load=()
# MINE_FD_LIMIT caps the mine's open files below the load generator's, to
# see what the mine does when it runs out (each miner holds two).
if [ -n "${MINE_FD_LIMIT:-}" ]; then
  pin_mine=(prlimit --nofile="$MINE_FD_LIMIT")
fi
if [ -n "${MINE_CPUS:-}" ]; then
  pin_mine+=(taskset -c "$MINE_CPUS")
  all="$(seq -s, 0 $(( $(nproc --all) - 1 )))"
  rest="$(comm -23 <(tr , '\n' <<<"$all" | sort) <(tr , '\n' <<<"$MINE_CPUS" | sort) | paste -sd,)"
  [ -n "$rest" ] && pin_load=(taskset -c "$rest")
fi

CHAIN_TIP_PORT="$tip" node "$here/../conformance/chain-tip.mjs" >/dev/null & pids+=($!)
RUST_LOG="${RUST_LOG:-warn}" "${pin_mine[@]}" "$bin" mint run \
  --data-dir "$work" \
  --listen "127.0.0.1:$port" --mint-url "http://127.0.0.1:$port" \
  --stratum-bind "127.0.0.1:$stratum" --control-bind "127.0.0.1:$control" --control-allow-open \
  --upstream "stratum+tcp://127.0.0.1:$pool" --allow-private-pools \
  --price fixed --msat-per-pih 600 --lightning fake --nostr-relays "" \
  --epochs --epoch-esplora "http://127.0.0.1:$tip/api" \
  > "$work/mine.log" 2>&1 & mine_pid=$!
pids+=("$mine_pid")

for _ in $(seq 60); do
  curl -sf "http://127.0.0.1:$port/v1/info" >/dev/null && break
  sleep 1
done
curl -sf "http://127.0.0.1:$port/v1/info" >/dev/null || { cat "$work/mine.log"; exit 1; }
# Wait for the epoch clock to read the stand-in chain tip.
for _ in $(seq 30); do
  curl -sf "http://127.0.0.1:$port/v1/hashu/epochs" >/dev/null && break
  sleep 1
done
# Stock to sell, as an operator adds a rental: enough that the load never
# runs the mine out.
curl -sf -X POST "http://127.0.0.1:$control/api/capacity" \
  -H 'content-type: application/json' \
  -d '{"rentals":[{"ths":1000000,"hours":24}]}' >/dev/null

cd "$here"
status=0
MINT_URL="http://127.0.0.1:$port" STRATUM="127.0.0.1:$stratum" \
  CONTROL_URL="http://127.0.0.1:$control" POOL_PORT="$pool" MINE_PID="$mine_pid" \
  "${pin_load[@]}" node load.mjs "$@" || status=$?
kill -0 "$mine_pid" 2>/dev/null || { echo "the mine exited during the run"; status=1; }
echo "mine log: $work/mine.log ($(grep -c ERROR "$work/mine.log" || true) ERROR lines)"
exit "$status"
