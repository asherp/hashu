#!/usr/bin/env bash
# Start a Hashu mine as the live one runs (epochs on, fixed price) with
# fake Lightning, then run the NUT conformance checks against it.
#   conformance/run.sh [path/to/hashu]   (default: target/debug/hashu)
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
bin="${1:-$here/../target/debug/hashu}"
work="$(mktemp -d)"
port="${MINT_PORT:-8088}"
control="${CONTROL_PORT:-3334}"
pids=()
cleanup() { kill "${pids[@]}" 2>/dev/null || true; }
trap cleanup EXIT

tip="${CHAIN_TIP_PORT:-3350}"
CHAIN_TIP_PORT="$tip" node "$here/chain-tip.mjs" & pids+=($!)
RUST_LOG="${RUST_LOG:-warn}" "$bin" mint run \
  --data-dir "$work" \
  --listen "127.0.0.1:$port" --mint-url "http://127.0.0.1:$port" \
  --stratum-bind 127.0.0.1:0 --control-bind "127.0.0.1:$control" --control-allow-open \
  --upstream stratum+tcp://127.0.0.1:9 \
  --price fixed --msat-per-pih 600 --lightning fake --nostr-relays "" \
  --epochs --epoch-esplora "http://127.0.0.1:$tip/api" \
  > "$work/mine.log" 2>&1 & pids+=($!)

for _ in $(seq 60); do
  curl -sf "http://127.0.0.1:$port/v1/info" >/dev/null && break
  sleep 1
done
curl -sf "http://127.0.0.1:$port/v1/info" >/dev/null || { cat "$work/mine.log"; exit 1; }
# Stock to sell: a rental, as an operator adds one.
curl -sf -X POST "http://127.0.0.1:$control/api/capacity" \
  -H 'content-type: application/json' \
  -d '{"rentals":[{"ths":100,"hours":24}]}' >/dev/null

cd "$here"
status=0
MINT_URL="http://127.0.0.1:$port" npm test || status=$?
[ "$status" -eq 0 ] || tail -50 "$work/mine.log"
exit "$status"
