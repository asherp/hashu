# Load test results, 2026-12-05

Measured with `loadtest/run.sh` on a cloud dev box (4 vCPU Intel Xeon
@ 2.10 GHz, 16 GB). The mine was **pinned to one CPU** (`MINE_CPUS=0`) to
compare with the 1 vCPU / 2 GB droplet in `deploy/DIGITALOCEAN.md`; the load
ran on the other three. Release build, epochs on, fixed price, cdk's fake
Lightning, no TLS (Caddy is not in front). "Before" is `af8a90d` (main);
"after" adds this PR's two fixes. Every number below was measured in these
runs; nothing is estimated unless it says so.

## The short version

| What | Measured on 1 CPU | First thing that gave |
|---|---|---|
| Wallet reads (`/v1/info`, `/v1/keys`, `/v1/keysets`, `/v1/hashu/epochs`) | before: 190–550 req/s; after: 15,700–23,800 req/s, p99 under 25 ms at 128 clients | before: mine CPU at 99% (future epoch keysets derived on every GET); after: the load generator |
| Buy (quote, pay, mint) | 92 buys/s at 256 buyers, 0 errors | fake Lightning's own ~2 s pay time dominates |
| Swap + checkstate | 238 swaps/s + 238 checkstates/s, 0 errors, mine CPU 30% | the load generator (three JS threads), not the mine |
| Proxy, miners each sending 1 share/s | 8,000 miners, 7,995 shares/s, p99 4.4 ms, mine CPU 44%, 277 MB | open-file limit: each miner holds 2 descriptors; at 20,000 the mine **exited** (fixed here) |
| Redemptions | 200 at once to one pool with 400 rigs: all filled, melt quote p99 1.3 s, mine CPU 46% | none hit; fill time (~57 s) is the router's one-minute pacing |
| Share stream (WebSocket) | 256 watchers, 14,077 messages/s, p99 175 ms | the 256-stream cap (503 above it, by design); memory grew with watchers × backlog (fixed since, see below) |
| NUT-18 redeem requests | 17.9 paid requests/s at 64 payers, 0 errors | none hit (pay p99 1.2 s at 64) |

## What broke

1. **Every GET derived the future epoch keysets** (`list_future_keysets`
   wraps the whole mine and derived a keyset per future epoch, 41 BIP-32
   children each, with a fresh secp256k1 context, before looking at the
   path). On one CPU that capped every read at about 500 req/s and
   `/v1/hashu/epochs` at about 190 req/s, with the mine at 99% CPU. Fixed:
   the layer only derives for `/v1/keysets` and `/v1/keys/{id}`, and
   `Epochs::keyset_for` caches derived keysets and shares one context.

   | Endpoint, 1 CPU, 32 clients | before req/s (p99) | after req/s (p99) |
   |---|---|---|
   | `GET /v1/info` | 537 (87 ms) | 18,379 (10.6 ms) |
   | `GET /v1/keys` | 539 (92 ms) | 14,553 (10.3 ms) |
   | `GET /v1/keysets` | 525 (103 ms) | 23,788 (10.4 ms) |
   | `GET /v1/hashu/epochs` | 186 (279 ms) | 20,353 (11.3 ms) |

2. **The mine exited when it ran out of file descriptors.** With 12,000
   miners against a 20,000 open-file limit, `accept` failed with `EMFILE`
   and the error ended the whole process (mint, proxy, everything). Fixed:
   the Stratum accept loops log, wait 250 ms and carry on. Checked with
   the mine capped at 2,048 files: 1,015 miners kept mining at 1,015
   shares/s while the 485 that didn't fit were refused, and the mine stayed
   up. **Check the live container's limit** (`docker compose exec hashu
   cat /proc/1/limits`): it sets how many miners the droplet can hold, at
   two descriptors per miner.

3. **Share-stream memory grew with every watcher** (fixed in a follow-up
   PR). Each stage below opens 250 wallets at `from=0` on one redemption
   with 50 rigs, for 10 s:

   | Build (1 CPU) | peak RSS per stage | mine CPU per stage | credited → received p50 |
   |---|---|---|---|
   | before | 82, 219, 324, 467, 562, 674 MB | 9, 12, 16, 19, 20, 23% | 28–40 ms |
   | after | 77, 94, 94, 94, 94, 97 MB | 9, 13, 15, 17, 20, 24% | 22–39 ms |

   It was not a leak but a peak: a heap profile (heaptrack) put 169 MB of
   a 282 MB peak in `serde_json` maps built in the share stream. Each new
   stream built its whole backlog at once (pages of 1,000 shares as
   `serde_json::Value`, about 1 KB a share, into a 64-message queue), so
   250 wallets opening together held 250 copies of a backlog that grew
   by ~550 shares a stage. glibc then kept the freed pages, so RSS stayed
   up. Now a stream reads its next page (100 shares) only once its socket
   has taken everything queued, and queues compact JSON text, so a stream
   holds one page at most.

   Smaller pages first cost twice the CPU: every page read rehashed the
   redemption's whole Merkle tree for the root (`MerkleTree::root` was
   O(shares), under the audit lock). The tree now keeps the roots of its
   perfect subtrees as shares are appended, so the root costs O(log n);
   the HTTP shares route and proofs gain the same.

4. **Thousands of miners connecting in the same instant** (a mine restart):
   at 4,000 at once, 130 (3%) were closed during the handshake with
   nothing logged at `warn`, and connects took up to 2.1 s (kernel SYN
   backlog; tokio listens with a backlog of 1,024). Staggered at 1,000 per
   second, 8,000 connected with no failures. Cause of the 130 not pinned
   down; the simulated pool shares one Node thread with the miners.

## Details (after the fixes, mine on 1 CPU)

Proxy (each miner one share per second, all connecting at once except
where noted):

| Miners | Shares/s through | submit p50 / p99 | Mine CPU | Mine RSS | Failed connects |
|---|---|---|---|---|---|
| 100 | 95 | 0.7 / 2.1 ms | 1.4% | 67 MB | 0 |
| 1,000 | 991 | 2.0 / 7.5 ms | 5.4% | 82 MB | 0 |
| 4,000 | 3,864 | 1.6 / 16.5 ms | 17.4% | 167 MB | 130 |
| 4,000 (1,000/s) | 3,998 | 0.4 / 2.6 ms | 22.7% | 151 MB | 0 |
| 8,000 (1,000/s) | 7,995 | 0.6 / 4.4 ms | 43.7% | 277 MB | 0 |
| 12,000 (1,000/s), before fix | – | – | – | – | mine exited at the file limit |

Redemptions of 1,024 TiH each, 400 rigs mining:

| Open at once | All filled | Fill p50 / p99 | melt quote p99 | status p99 | Mine CPU |
|---|---|---|---|---|---|
| 1 | yes | 38.2 s | 3 ms | 3.6 ms | 2.9% |
| 10 | yes | 56.8 / 56.9 s | 69 ms | 4.5 ms | 4.4% |
| 50 | yes | 56.7 / 57.2 s | 208 ms | 8.1 ms | 12.6% |
| 200 | yes | 56.3 / 58.0 s | 1,334 ms | 55 ms | 46.3% |

`POST /v1/melt/hashrate` answers only when the redemption fills, or with
code 20005 after cdk's wait times out (the redemption stays open). Wallets
should poll `GET /checkout/api/redemption/{id}` or open the share stream.

Share stream (one redemption, 50 rigs):

| Watchers | Opened | open p99 | credited → received p50 / p99 | Mine CPU |
|---|---|---|---|---|
| 10 | 10 | 8 ms | 3 / 48 ms | 1.6% |
| 100 | 100 | 120 ms | 20 / 80 ms | 7.8% |
| 250 | 250 | 641 ms | 43 / 114 ms | 20.6% |
| 300 | 256 (44 refused, cap) | 849 ms | 43 / 175 ms | 22.9% |

Buy (`mint`), swap and redeem requests: see `loadtest-results.md` from a run;
at 256 concurrent buyers the mine served 92 complete buys/s (1,540 quote
polls/s) at 29% CPU with no errors; swap and checkstate held 238/s each at
30% CPU, limited by the load generator.

## Compared with the droplet

The droplet runs the mine on 1 vCPU / 2 GB next to phoenixd (a JVM),
Caddy (TLS) and the MDK demo, so it has less than the whole CPU and memory
measured here, and real Lightning and pool round trips add latency these
runs don't have. With that said, on one CPU after the fixes the mine was
nowhere near CPU-bound for any realistic Hashu load: 8,000 miners used 44%
of the core and 277 MB. The limits that matter on the droplet are the open
file limit (two per miner, plus wallets' HTTP and WebSocket connections)
and the share-stream memory retention, which on 2 GB would run out after
roughly 1.5 million streamed share messages (arithmetic from the ~1 KB per
message measured above, not observed).
