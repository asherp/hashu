# Hashu

[![tests](https://github.com/asherp/hashu/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/asherp/hashu/actions/workflows/ci.yml?query=branch%3Amain)
[![coverage](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fasherp%2Fhashu%2Fbadges%2Fcoverage.json)](https://github.com/asherp/hashu/actions/workflows/ci.yml?query=branch%3Amain)

[![hashu-core coverage](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fasherp%2Fhashu%2Fbadges%2Fcoverage-hashu-core.json)](https://github.com/asherp/hashu/actions/workflows/ci.yml?query=branch%3Amain)
[![hashu-mint coverage](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fasherp%2Fhashu%2Fbadges%2Fcoverage-hashu-mint.json)](https://github.com/asherp/hashu/actions/workflows/ci.yml?query=branch%3Amain)
[![hashu-proxy coverage](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fasherp%2Fhashu%2Fbadges%2Fcoverage-hashu-proxy.json)](https://github.com/asherp/hashu/actions/workflows/ci.yml?query=branch%3Amain)
[![hashu-cli coverage](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fasherp%2Fhashu%2Fbadges%2Fcoverage-hashu-cli.json)](https://github.com/asherp/hashu/actions/workflows/ci.yml?query=branch%3Amain)
[![hashu-relay coverage](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fasherp%2Fhashu%2Fbadges%2Fcoverage-hashu-relay.json)](https://github.com/asherp/hashu/actions/workflows/ci.yml?query=branch%3Amain)

A hashrate proxy fused with a Cashu mint. Buyers pay Lightning, receive
Chaumian hash vouchers: blind-signed tokens denominated in hashes
(`TiH`, tebihash: 2^40 hashes, exactly 256 difficulty-1 shares), and
redeem them to direct real hashrate at a pool of their choice. Prices are
quoted in msat per PiH (2^50 hashes = 1,024 TiH). 1 TH/s for an hour is
about 3,274 TiH. See [#90](https://github.com/asherp/hashu/issues/90) for
why the unit moved from terahash-hours (THH) to TiH.

Hashu is **self-hosted software**, not a service. Anyone with hashrate
can run a Hashu instance and start issuing vouchers backed by it. The
trust model, components, and on-the-wire artifacts are described in
[ARCHITECTURE.md](ARCHITECTURE.md).

- Domain: **hashu.io**
- Language: Rust (workspace)
- License: MIT or Apache-2.0 (dual)

## Status

Working mint, live on mainnet at <https://mint.hashu.io>. Built at the
bitcoin++ Seoul 2026 hackathon. Buyers pay with Lightning (phoenixd) or
dollar stablecoins, get TiH vouchers, and redeem them by pointing real
hashrate at their own pool. The mint never pays out bitcoin.

| Component | Status | Where |
|---|---|---|
| Mint daemon: `hashu mint run` (mint + payment rails + proxy + control API) | done | `hashu-cli::mint` |
| Lightning payment rail via phoenixd (LSP fees absorbed) | done | `hashu-mint::phoenixd` |
| Stablecoin rails: USDT on Ethereum, USDC on Base (per-coin chain config) | done | `hashu-mint::tether` |
| `hashrate` melt method via cdk (redemption ledger + `MintPayment` backend) | done | `hashu-core::redemption`, `hashu-mint::melt` |
| Stop a redemption partway and get change back | done | `hashu-cli::orders` |
| NUT-24 paid redeem (`POST /api/redeem` with `X-Cashu`) | done | `hashu-cli::paid` |
| Sales capped at rented capacity (MiningRigRentals sync) + own rigs' stock, topped up hourly from EWMA hashrate | done | `hashu-mint::capacity` |
| Stratum V1 proxy: share counting, seamless pool switching, size-aware routing | done | `hashu-proxy::{stratum,router}` |
| Per-redemption share tree + audit API (`GET /redemptions/{id}/root`, `/proof/{n}`) | done | `hashu-proxy::{audit,control}` |
| Home pools: Bitaxes and other rigs on one endpoint | done | `hashu-proxy::home` |
| Supplier-scoped routing (each order stays on its supplier's rigs) | done | `hashu-proxy::suppliers` |
| Buyer checkout and order page (Lightning QR or stablecoin, token QR, redeem) | done | `hashu-cli::checkout` |
| Vouchers as English words (Glossia) | done | `hashu-cli::words` |
| Mint operator GUI (hashrate, delivery, obligations, capacity, heat, pause/markup) | done | `hashu-cli::operator` |
| Hashprice oracles: Esplora, Luxor, MiningRigRentals | done | `hashu-mint::oracle` |
| MDK heater stack: Worker + app switching pools on redeem, thermostat | done | [`mdk/`](mdk/README.md) |
| Hosted mint per supplier (`alice.hashu.io`) | in progress | — |
| Streaming redemption with change via NUT-08 blanks | design ([#44](https://github.com/asherp/hashu/issues/44)) | — |
| Redeem to TLS (`stratum+ssl://`) and Stratum V2 (`stratum2+tcp://host/<key>`) pools, translated per connection with SRI crates | done | `hashu-proxy::{upstream,sv2}` |
| Stratum V2 for miners (encrypted miner-facing port) | design ([#53](https://github.com/asherp/hashu/issues/53)) | — |
| TEE-held mint keys and attested share counting | design ([#47](https://github.com/asherp/hashu/issues/47)) | — |

Over 350 tests across the workspace, including a loopback end-to-end test
for the proxy that asserts an accepted share gets committed to the
per-connection share tree (and a rejected one does not).

## Wallet compatibility

Hashu vouchers are ordinary Cashu tokens in the unit `tih`, so any Cashu
wallet that handles a custom unit can hold them. Only a Hashu-aware
wallet can melt them for hashrate itself, because that uses the custom
NUT-05 `hashrate` method. Any other wallet that pays NUT-18 payment
requests over HTTP can still redeem: set the pool on the mine's
`/checkout/` page under **Pay from a wallet** (or `POST
/checkout/api/redeem-request`), and pay the `creqA…` request it shows.
The mine melts the TiH it receives as hashrate to that pool. The mine never pays out sats, so a wallet that
tries to pay a Lightning invoice from a Hashu mine should be refused
cleanly and lose nothing.

| Wallet | Version tested | Date | Add mine | Unit display | Buy (Lightning) | Send / receive | P2PK (NUT-11) | HTLC (NUT-14) | Epoch change | Future-epoch vouchers | Lightning payout refused | Redeem hashrate |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| [Hashu wallet](https://github.com/asherp/hashu.me) | main @ `1a65a77` | 2026-12-02 | Yes | Yes, scaled (TiH, PiH, THh) | Yes | Yes | Not tested | Not tested ¹ | Not tested | Yes, held and sent within their epoch | Not offered | Yes |
| [Cashu.me](https://github.com/cashubtc/cashu.me) | `6939b91` (cashu-ts 4.13) | 2026-12-01 ² | Yes | Partly: `TIH 2,048.00` ³ | Yes | Yes | Not tested | Not tested | Yes, 1:1 | Refused in plain words until the epoch starts, then received | Yes | Yes, by paying the mine's payment request ⁶ |
| [blindsig](https://github.com/Random21m/blindsig) | 1.27.0 @ `41199b5` (cashu-ts 4.14.1) | 2026-12-04 | Yes | Yes: `2,048 tih` ⁴ | Yes | Yes | Yes | Yes | Yes, 1:1 | Refused in plain words, "Receive later" parks the token, one tap claims it once the epoch starts | Yes | Yes, by paying the mine's payment request ⁶ |
| [cdk-cli](https://github.com/cashubtc/cdk) | 0.18.4 | 2026-12-02 | Yes, with `--unit tih` ⁷ | Yes: `2048 tih` | Yes | Yes | Yes | Yes | Yes, 1:1 | Refused with the mine's text, behind "Unknown error response"; keep the token and receive it again once the epoch starts | Yes | Yes, with `pay-request` ⁶ ⁸ |
| [Minibits](https://github.com/minibits-cash/minibits_wallet) | 0.4.5-beta.9 @ `fd2b7b9` (cashu-ts 4.11), own code only ⁵ | 2026-12-16 | Added, but with no keysets (`tih` skipped) | No | No | No: "Wallet does not support tih unit." | No | No | — | — | — (can't hold TiH) | No: refuses `tih` payment requests |
| Nutstash | — | — | Not yet tested | | | | | | | | | |
| eNuts | — | — | Not yet tested | | | | | | | | | |
| Macadamia | — | — | Not yet tested | | | | | | | | | |
| [Zeus](https://github.com/ZeusLN/zeus) (Cashu) | 13.2.6-alpha @ `81ea026` (CDK 0.18.7), source + CDK only ⁹ | 2026-12-16 | Added, but as an empty `sat` mine | No: "This token has a unit that is not supported: tih" | No ("Unknown Keyset") | No: Claim is greyed out | No | No | — | — | — (can't hold TiH) | No: Zeus doesn't pay NUT-18 requests |

Except Minibits and Zeus (notes 5 and 9), all tests ran against a local Hashu mine with
epochs on and a fake Lightning backend, not against the live mine. "Epoch change" means
vouchers from an expired epoch still count, still send, and swap 1:1
into the current epoch. "Future-epoch vouchers" are vouchers dated to an
epoch that hasn't started; the mine refuses to swap them across epochs
with error code 11099 and the text "These hashes are dated to epoch N,
which starts at block X … Keep the token and receive it then."

1. The Hashu wallet builds HTLC locks only to answer a NUT-18 payment
   request that asks for one. The mine passes the NUT-11 and NUT-14
   checks in [`conformance/`](conformance/).
2. Cashu.me is pinned to `6939b91` and tested on every hashu.me pull
   request (`stock-cashu-me` job in hashu.me), plus nightly against
   upstream main. The future-epoch row reflects the mine's plain-words
   refusal added on 2026-12-02; before that, Cashu.me showed cashu-ts's
   internal `StaleKeysetError` text.
3. Cashu.me formats any three-letter unit as a currency: upper case, two
   decimal places and no PiH or THh scaling. All epochs add up to one
   total.
4. blindsig 1.26.4 showed "0 sat" in its mint list for a mine with only
   the `tih` unit while a sat mint was active. That was fixed upstream in
   1.27.0 ([blindsig#22](https://github.com/Random21m/blindsig/issues/22)),
   and the list now shows the TiH balance. blindsig can't use its mint
   auditor on a Hashu mine, which only audits sat mints over Lightning.
   Its mint health panel (MintRadar) does show uptime for one.
5. Minibits row from its own store code, run in its jest suite against
   the live mine, not from the app on a phone. Minibits only takes units
   `btc`, `sat`, `msat`, `usd` and `eur`, so it keeps the mine as "Hashu"
   with no balance and refuses `tih` tokens and payment requests before
   contacting the mine. It accepts `.onion` mines.
6. Tested 2026-12-02: Cashu.me opens the `creqA…` request as "Payment
   request via HTTP" with the amount fixed, and Pay posts the TiH to the
   mine, which opens the redemption. cdk-cli 0.18.4 `pay-request` does the
   same, and so does blindsig 1.27.0 (tested 2026-12-04), which shows the
   request's description and "Delivery: HTTP POST" before paying. Wallets
   that only pay requests over Nostr can't pay these yet. The request
   names only the mine (no NUT-18 `mp`), and TiH from a different mine is
   refused before anything is spent: only the mine that issued TiH can
   redeem it.
7. cdk-cli's default unit is `sat`, and a mine with no `sat` unit answers
   that with "Unknown Keyset", so every command needs `--unit tih`. An
   order under the minimum shows "Amount must be between `0` and `0` is
   `0`": cdk-cli drops the mine's numbers from the error.
8. `cdk-cli melt --method` only takes `bolt11`, `bolt12`, `bip353` and
   `onchain`, so cdk-cli can't use the `hashrate` method itself. It
   redeems by paying the mine's payment request instead (note 6).
9. Zeus row from Zeus's source and from CDK 0.18.7 (the library Zeus
   wraps) run against the live mine the way Zeus calls it, not from the
   app itself. Zeus opens every Cashu wallet in unit `sat` (Android and
   iOS map any other unit to `sat`), marks tokens in any unit but `sat`
   as unsupported and disables Claim. Called directly, CDK's `sat`
   wallet adds the mine, shows 0, gets "Unknown Keyset" for a Lightning
   mint quote and refuses a `tih` token with "Unsupported unit" before
   contacting the mine, so nothing is spent. Zeus has no NUT-18 payment
   request scanner. A TiH token sent to Zeus stays with the sender.
   Zeus also can't take Hashpool payouts: on 2026-12-16 a token from
   Hashpool's sats mint (unit `msat`) pasted into Zeus on a phone showed
   "This token has a unit that is not supported", so sats earned by
   redeeming to Hashpool (the Hashu wallet's default) can't be moved
   into Zeus. Minibits lists `msat` among its units and its receive
   screen accepts `msat` tokens (code read, not tried).

Stock wallets don't check the mine's 1,024 TiH minimum before asking for
an invoice, so an order under it shows the mine's raw range error.

## Build

You need a recent stable Rust toolchain plus `protoc` on `PATH` (the
`cdk-signatory` build script invokes it).

```bash
brew install protobuf            # macOS
# or: apt install protobuf-compiler

git clone https://github.com/asherp/hashu && cd hashu
cargo build --release
```

The binary lands at `target/release/hashu`. To install on `$PATH`:

```bash
cargo install --path hashu-cli
```

Or install the published crate from crates.io (still needs `protoc`):

```bash
cargo install hashu --locked
```

The CLI crate is published as `hashu` (source in `hashu-cli/`). The library crates are `hashu-core`, `hashu-proxy` and `hashu-mint`.

## Quick start

### 1. Generate operator state

```bash
hashu init
```

Prompts for instance URL, profile fields (name / about / nip05 / lud16
/ website — all optional), the hashprice oracle (`esplora`, `luxor` or `mrr`)
with a sensible URL default per source, and a relay list. Writes
`~/.hashu/nostr.nsec` (mode 0600), `~/.hashu/manifest_state.json`, and
prints the operator's `npub`.

`hashu init --no-interactive` writes a stub state with placeholder
fields you edit by hand.

### 2. Inspect or update state

```bash
hashu config show
hashu config set --instance-url https://mint.example.com
hashu config set --oracle-source luxor      # auto-resets oracle URL to Luxor's default
hashu config set --relays "wss://relay.damus.io,wss://nos.lol"
```

### 3. Publish the operator manifest

```bash
hashu manifest dry-run --keyset-id 00deadbeefcafebab    # sign + print, no relay contact
hashu manifest publish --keyset-id 00deadbeefcafebab    # actually push to configured relays
```

The manifest is a kind 0 event whose `content` merges standard nostr
profile fields with a namespaced `hashu` object listing your instance
URL, supported units (`TiH`), supported melt methods, oracle source,
and an **append-only** history of mint keyset IDs. Append-only means
rotated keysets stay in the list with `status: "retired"` rather than
disappearing — preserving attestation for tokens issued under prior
keysets even though kind 0 is replaceable.

The `--keyset-id` flag is a placeholder until cdk integration lands;
later it'll be read from the running mint via the `KeysetSource`
trait.

### 4. Query a hashprice sample

```bash
hashu oracle ping                                            # Esplora @ blockstream.info
hashu oracle ping --source luxor                             # needs LUXOR_API_KEY
hashu oracle ping --base-url https://my-esplora.example.com/api
hashu oracle ping --network testnet4                         # Esplora @ mempool.space/testnet4
hashu oracle ping --source mrr --network testnet4            # MRR rental floor + Testnet4 cost per block
```

`--network` picks the public Esplora for `bitcoin` (default),
`testnet4`, `testnet` (Testnet3) or `signet`. Esplora pings also print
the chain's real difficulty and the TiH one expected block costs; on
Testnet4 that skips BIP 94 difficulty-1 blocks (≈1.04e9 real difficulty
≈ 4.06M TiH, or 1.24 PH-hours, per block on 2026-11-05).

For a Testnet4 mint, price TiH with `--source mrr`: the
MiningRigRentals SHA-256 rental floor (BTC/PH/day, public, no key) is
what the hashrate actually costs, whichever chain it mines. Combined
with Testnet4's real difficulty it gives the BTC cost of one expected
block (≈0.00045 BTC/PH/day × 1.24 PH-hours ≈ $1.76 on 2026-11-05, as
read by `fx-faucet`'s `btc-rent.py market`). The Esplora hashprice on a
testnet is in test sats.

### 5. Run the Stratum V1 proxy

```bash
hashu proxy run --upstream stratum+tcp://your-pool.example.com:3333
```

Listens on `0.0.0.0:3333` (configurable via `--bind`) and forwards
every accepted miner to the configured upstream pool. As traffic flows
the proxy maintains a per-connection [share commitment tree
(§4.7.2)](ARCHITECTURE.md): each accepted share is reconstructed into
its 80-byte block header, packaged into a `ShareLeaf`, and appended.
On disconnect the final root + leaf count is logged. Periodic metric
snapshots (including `shares_committed`) are logged via `tracing`.
With `--control-bind 127.0.0.1:3334` the proxy also serves a small HTTP
control API (`GET /status`: redemptions and progress) that the
[MDK heater app](mdk/README.md) polls to switch miners onto the proxy.

**Share audit.** Every share credited to a redemption is also appended to
that redemption's own Merkle tree (all miners serving it, in credit
order). Leaves hold only PoW evidence: block header, `target_bits`,
`ntime`, `seq`.

```bash
curl -s 127.0.0.1:3334/redemptions/$ID/root
# {"id":"…","root":"<hex or null>","leaf_count":42}
curl -s 127.0.0.1:3334/redemptions/$ID/proof/7
# {"root":"…","tree_size":42,"leaf_index":7,"leaf_hash":"…",
#  "leaf":{"preimage":"<80-byte header hex>","target_bits":…,"ntime":…,"seq":7},
#  "siblings":["…", …]}
```

To check a share: rebuild `leaf_hash = SHA256(u32_be(80) ‖ header ‖
u32_be(target_bits) ‖ u32_be(ntime) ‖ u64_be(seq))`, fold it with
`siblings` per RFC 6962 §2.1.1 (`hashu_core::share::verify_inclusion`)
to get `root`, then double-SHA256 the header and compare it with the
target. Signed nostr publication of roots is still planned.

### 6. Run the mint

`hashu mint run` is the whole Hashu node in one process: the cdk mint for
`TiH`, the payment rails that sell it, the `hashrate` redemption method,
the Stratum proxy that fills redemptions, and the control API the
[MDK app](mdk/README.md) polls.

```bash
# Mainnet Lightning via phoenixd (same variables as overpay), USDT on
# Ethereum mainnet and USDC on Base,
# priced from the MiningRigRentals floor. HASHU_UPSTREAM (or --upstream) is
# required: the pool miners mine to when no redemption is open.
export PHOENIXD_URL=http://127.0.0.1:9740 PHOENIXD_PASSWORD=...
export HASHU_UPSTREAM=stratum+tcp://your-pool.example.com:3333
hashu mint run \
  --usdt-deposit 0xYourAddress --usdc-deposit 0xYourAddress --usd-per-btc 100000 \
  --mint-url https://mint.example.com
```

| Port | What |
|---|---|
| `0.0.0.0:8085` (`--listen`) | Cashu mint API: `/v1/info`, `/v1/keys`, `/v1/mint/quote/{bolt11,usdt,usdc}`, `/v1/melt/quote/hashrate`, …, the buyer **checkout page** at `/checkout/`, and the NUT-24 paid redeem endpoint `POST /api/redeem` |
| `0.0.0.0:3333` (`--stratum-bind`) | Stratum proxy for miners |
| `127.0.0.1:3334` (`--control-bind`) | **Operator GUI** at `/`, its API under `/api/`, and the control API: `GET /status`, `GET /redemptions/{id}/root`, `GET /redemptions/{id}/proof/{n}` |

- **Lightning** (`--lightning phoenixd|fake|off`): phoenixd is used when
  `PHOENIXD_URL` or `PHOENIXD_HOSTPORT` is set. It only buys `TiH`; the
  mint never pays out. `fake` pays every invoice by itself, for rehearsals.
- **Stablecoins** (USDT, USDC): each is on when its `--usdt-deposit` /
  `--usdc-deposit` is set, as methods `usdt` and `usdc`. Each coin has its
  own chain: USDT defaults to Ethereum mainnet (12 confirmations), USDC to
  Circle's native USDC on Base (30 confirmations); change one with
  `--usdc-token`, `--usdc-rpc`, `--usdc-chain-id` (same for `usdt`).
  Open quotes are kept in `<data-dir>/{usdt,usdc}-quotes.json` so a restart loses none. Price both with `--usdt-per-pih 0.0006` (dollars per PiH) or derive
  it from sats with `--usd-per-btc`.
- **Price** (`--price mrr|esplora|fixed`): MRR rental floor by default,
  converted to msat per PiH (≈ 625 msat/PiH is ≈ 2 sats per TH-hour);
  `--msat-per-pih` is the fixed price, and the fallback while a live
  source has no fresh sample. `--markup-bps` adds the operator's margin.
  Lightning invoices round the total up to whole sats. The smallest
  purchase and the default smallest redemption are 2^10 TiH = 1 PiH (≈ 0.31 THH).
- **Redemption**: a wallet melts `TiH` with method `hashrate` and request
  `{"pool_url", "worker_name", "amount_tih", "nonce"?, "fallback_pools"?}`. The proxy routes
  miners to that pool under that worker until the amount is filled, then
  the melt turns `PAID`. `fallback_pools` (up to 3 of
  `{"pool_url", "worker_name", "worker_password"?}`) are tried in order
  when the pool can't be dialed, refuses the authorize, drops the session
  or rejects 10 shares in a row; that pool is skipped for 60 s, then
  tried again. Shares on any of them fill the same redemption. `--upstream` (`HASHU_UPSTREAM`, required) is where miners go otherwise.
- **Redeem over HTTP 402** ([NUT-24](https://github.com/cashubtc/nuts/blob/main/24.md)):
  `POST /api/redeem` with `{"pool_url", "worker_name", "worker_password"?, "amount_tih"?, "fallback_pools"?}`.
  Without payment it answers `402 Payment Required` and an `X-Cashu`
  header holding a NUT-18 request (`creqA…`: `a` = `amount_tih`, default
  the smallest redemption; `u` = `tih`; `m` = this mint). Retry with a
  `cashuB…` TiH token in `X-Cashu` to open the redemption; the reply has
  `redemption_id` and a `status_url`. A token from another mint, in
  another unit or worth less than `a` gets `400`. The whole unspent token
  is redeemed, so paying more buys more hashrate. Any NUT-24 client
  works, and so does `curl`:

  ```bash
  body='{"pool_url":"stratum+tcp://pool.example:3333","worker_name":"me.rig1","amount_tih":4096}'
  curl -si -X POST https://mint.hashu.io/api/redeem -d "$body"          # 402 + X-Cashu: creqA…
  curl -s  -X POST https://mint.hashu.io/api/redeem -d "$body" -H "X-Cashu: cashuB…"
  ```

  The 402 plumbing (`hashu-cli/src/paid.rs`) takes any number of payment
  schemes, so L402 can be added next to Cashu on the same endpoint.
- State lives in `--data-dir` (`mint.sqlite`, `seed.hex`, plus
  `redemptions.jsonl` and `share-audit.jsonl`). Open redemptions and their
  share trees are replayed on startup, so a restart resumes them.
- **Operator GUI** (`http://127.0.0.1:3334/`): real-time hashrate through
  the proxy (from accepted shares, difficulty × 2^32 hashes each, averaged
  over `--hashrate-window` seconds), the current redemption's delivered
  TiH against its target, outstanding obligations (vouchers held by users,
  paid-but-unminted quotes, open redemptions), and controls to pause
  issuance or change the markup live. It trusts whoever can reach the
  port, like `POST /redemptions`: keep it on loopback or behind auth. It
  uses relative URLs, so it can sit behind a path prefix.
- **Checkout** (`http://<mint>/checkout/`): a buyer picks TiH, pays the
  invoice QR (or the USDT request), and gets a `cashuB` token; pasting it
  back with a pool and worker redeems it and shows the hashrate arriving.
  The daemon runs a throwaway wallet per checkout, so it briefly holds the
  buyer's vouchers; any Cashu wallet with the `tih` unit can skip the page.
  Per-pool redemption guides (OCEAN, Braiins, ViaBTC, F2Pool, solo pools,
  Testnet4) are in [docs/redeem/](docs/redeem/README.md).

To run your own mine on an internet-facing server (Docker Compose with
phoenixd and Caddy for TLS), one command on a fresh Ubuntu/Debian box
installs Docker, asks for your domain and pool, generates the passwords
and starts it:

```bash
curl -fsSL https://raw.githubusercontent.com/asherp/hashu/main/deploy/install.sh | sudo bash -s -- --auto-update
```

See [deploy/README.md](deploy/README.md) for the details and every setting.

Rehearse the whole loop without money or hardware:

```bash
hashu mint run --lightning fake --price fixed --msat-per-pih 625 \
  --upstream stratum+tcp://your-pool.example.com:3333
cargo run -p hashu --example buy_and_redeem -- \
  http://127.0.0.1:8085 bolt11 8192 stratum+tcp://your-pool.example.com:3333 yourname.worker1
```

Or do the same from a browser: open `http://127.0.0.1:8085/checkout/` to buy
and redeem, and `http://127.0.0.1:3334/` to watch it as the operator.

## Workspace layout

```
hashu-core/    Pure data structures: share commitment tree, hashprice trait
hashu-mint/    Cashu mint integration, manifest publisher, oracle adapters
hashu-proxy/   Stratum V1 listener and forwarder
hashu-cli/     The 'hashu' operator binary
```

## Tests

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo llvm-cov --workspace --all-targets   # line coverage (cargo install cargo-llvm-cov)
```

CI (`.github/workflows/ci.yml`) runs the format check, clippy and the
whole test suite on every pull request and push to main, plus a coverage
run. Each push to main writes the line coverage to `coverage.json`, and
each crate's to `coverage-<crate>.json`, on the `badges` branch, which the
coverage badges above read; pull requests show the per-crate and per-file
coverage tables in the job summary. CI also starts a Postgres for the ops
database tests; to run them locally, point `HASHU_TEST_OPS_DB` at a
server (`postgres://user:pw@host:5432/postgres`, each test makes its own
database). Without it they are skipped.

The proxy has an integration test (`hashu-proxy/tests/integration.rs`)
that wires fake-miner ⇄ proxy ⇄ fake-pool over loopback and asserts on
`ProxyMetrics`.

## Design

[ARCHITECTURE.md](ARCHITECTURE.md) is the source of truth. Sections of
particular note:

- §1 Vision (self-hosted model)
- §4.1 Cashu mint (TiH unit, NUTs in scope)
- §4.2 Stratum proxy
- §4.4 Hashprice oracle adapter
- §4.7.1 Operator manifest (the kind 0 binding pattern)
- §4.7.2 Share commitment tree (PoW-only attestation, RFC 6962)
- §5 Voucher types & lifecycle
- §6 Trust model
- §9 Phased roadmap

## Contributing

This project is in early scaffolding. Expect API churn and
unstabilized internals. Issues, design feedback, and pull requests are
welcome via GitHub.

## License

Dual-licensed under either of:

- Apache License 2.0 (see [LICENSE-APACHE](LICENSE-APACHE))
- MIT License (see [LICENSE-MIT](LICENSE-MIT))

Contributions submitted are licensed under both.
