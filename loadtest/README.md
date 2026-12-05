# Load test

Latest measured results: [RESULTS.md](RESULTS.md).

Loads a **local** Hashu mine to find how much it handles and what gives
first. `run.sh` starts the mine as the live one runs (epochs on, fixed
price, fake Lightning, a large rental so stock never runs out), then
`load.mjs` ramps each scenario until it saturates (more than 1% errors or
p99 over 2 s) and writes what it measured.

Never point it at a live mine: it buys and redeems thousands of vouchers.

## Run

```bash
cargo build --release -p hashu --bin hashu
cd loadtest && npm ci && cd ..
loadtest/run.sh target/release/hashu                 # every scenario, ~25 min
loadtest/run.sh target/release/hashu proxy redeem    # some of them
MINE_CPUS=0 loadtest/run.sh target/release/hashu     # mine on one CPU, like a 1 vCPU droplet
```

Results go to stdout, `loadtest-results.json` and `loadtest-results.md`
(`OUT=` to rename). Each stage also samples the mine process from `/proc`:
mean CPU (% of one core), peak RSS, peak open files.

## Scenarios

| Scenario | What it loads | Ramp (env) |
|---|---|---|
| `reads` | `GET /v1/info`, `/v1/keys`, `/v1/keysets`, `/v1/hashu/epochs`, one at a time, closed loop | `READ_LEVELS` concurrent clients |
| `mint` | NUT-04 buy: `POST /v1/mint/quote/bolt11`, poll until fake Lightning pays (~2 s by itself), `POST /v1/mint/bolt11` | `MINT_LEVELS` |
| `swap` | NUT-03 swap then NUT-07 checkstate, each client re-swapping its own vouchers | `SWAP_LEVELS` |
| `proxy` | Simulated miners through the Stratum proxy to a stand-in pool, one share each per `SHARE_INTERVAL_MS` | `MINER_LEVELS` miners |
| `redeem` | `REDEEM_RIGS` miners mining while N `hashrate` melts open at once to a second pool; time until each fills | `REDEEM_LEVELS` redemptions of `REDEEM_TIH` |
| `streams` | N wallets watching one redemption's share WebSocket (`…/shares/ws`) while rigs fill it | `STREAM_LEVELS` watchers |
| `requests` | NUT-18 redeem requests: create, then pay from a "stock wallet" | `REQUEST_LEVELS` |

`STAGE_SECONDS` (default 10) is each stage's length; `POOL_DIFFICULTY`
(default 4096, so one share is 16 TiH) is what the stand-in pools ask.
`THREADS` (default: the CPUs the load may use) spreads the HTTP flows
over worker threads; one JS thread can't blind and unblind fast enough to
load the mine. `CONNECT_RATE` staggers miner connects (per second; default
all at once, like a mine restart). `MINE_FD_LIMIT` caps the mine's open
files to see what it does when it runs out. `DATA_DIR=/dev/shm` keeps the mine's SQLite and journals on tmpfs, to see
how much of a write path is disk.

## What is and isn't real

- The mine is the real binary with its real cdk mint, SQLite store,
  router, share journal and WebSocket stream.
- Lightning is cdk's fake backend: it pays every invoice after about 2 s.
  That wait is reported on its own row and is not the mine's.
- Miners and pools are simulated (`stratum.mjs`). Shares are not real proof
  of work: the stand-in pool accepts everything. The proxy doesn't check
  the hash itself (it trusts the pool's answer, as in production), so this
  still loads all of its work: parsing, forwarding, routing, crediting and
  journaling.
- Miners send subscribe and authorize back to back, as Bitaxe firmware
  does. A miner that waits for the subscribe answer first is placed after
  the proxy's 2 s authorize wait.
- No TLS: on the droplet Caddy terminates HTTPS in front of the mine and
  costs CPU of its own.
- The redemption fill time is mostly the router's pacing: an order's
  rate is capped so it spreads over about a minute.

`npm test` checks the harness itself (percentiles, summaries, the pool and
miner simulators).
