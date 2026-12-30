# Hashu — Architecture (Draft v0.1)

A hashrate proxy fused with a Cashu mint. Buyers pay Lightning, receive
Chaumian hash vouchers (blind-signed, denominated in hashes, as `TiH`), and redeem them to
direct real hashrate at a pool of their choice.

Domain: **hashu.io**
License: dual-licensed under MIT or Apache-2.0 (Rust ecosystem default)
Language: Rust

---

## 1. Vision

Today, buying hashrate is custodial, KYC-heavy, and contractually rigid.
Cashu gives us a privacy-preserving, blinded-signature bearer instrument.
A Stratum proxy gives us programmable control over where real hashrate
is pointed. Compose the two and you get a **bearer voucher for
hashing work** that can be transferred, swapped, melted to Lightning,
or redeemed for actual mining work — all without the mint knowing who
the holder is.

Hashu is **self-hosted software**, not a service. Anyone with hashrate
can run a Hashu instance and start issuing vouchers backed by it.
Spiritually closer to `fedimintd` or `cashu-mintd` than to a centralized
hashrate marketplace. Each Hashu instance is a single trust domain: one
operator, one mint, one pool of hashrate. Vouchers from different
operators interoperate through standard Cashu swaps but are issued
under separate trust assumptions. A Hashu mint sells computation and
never pays out bitcoin: `TiH` is redeemed only for hashrate, never
melted back to sats.

## 2. Core actors

| Actor                | What they do                                                                                              | Trust placed in Hashu                                       |
| -------------------- | --------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------- |
| **Operator**         | Runs Hashu. Sources hashrate (own ASICs / NiceHash / co-op / etc), holds mint signing keys + LN wallet.   | (this is the trusted role — see §6)                         |
| **Voucher buyer**    | Pays Lightning, receives `TiH` vouchers, redeems against a listed pool.                                   | Mint will redeem; proxy will route honestly.                |
| **Pool operator**    | Receives shares routed by Hashu on behalf of redeemers (or the operator's default pool during idle).      | None directly; just sees inbound stratum traffic.           |
| **Hashprice oracle** | Publishes sats/Th/day. Initial source: Luxor.                                                             | Operator selects; oracle is the pricing source-of-truth.    |

**Hashrate sourcing is out of scope.** How the operator obtains the
hashrate they direct — owning ASICs, buying via NiceHash / Mining Rig
Rentals, paying a co-located fleet, agreements with co-op miners — and
how they compensate that source is a relationship managed by the
operator outside Hashu. From Hashu's perspective there are simply
inbound Stratum connections it is authorized to direct.

## 3. System diagram

```
                     ┌────────────────────────────────────────────────┐
                     │                  Hashu Daemon                  │
                     │                                                │
   Lightning ◀──────▶│ ┌─────────────┐    ┌────────────────────────┐  │
                     │ │ Cashu Mint  │◀──▶│ Voucher Accounting     │  │
                     │ │ (cdk-mintd) │    │ - issuance ledger      │  │
                     │ └─────────────┘    │ - redemption schedule  │  │
                     │        ▲           │ - hashprice integral   │  │
                     │        │           └─────────┬──────────────┘  │
   Hashprice ───────▶│ ┌──────┴──────┐              │                 │
   (Luxor API)       │ │ Oracle Adp. │              ▼                 │
                     │ └─────────────┘    ┌────────────────────────┐  │
                     │                    │ Pool Routing Controller│  │
                     │                    └─────────┬──────────────┘  │
                     │                              │                 │
                     │                    ┌─────────┴──────────────┐  │
   Miners ──Stratum──▶│ Stratum Proxy ◀──┤ per-connection routing │  │
                     │ (V1 first, V2 next)│  table & share meter   │  │
                     │                    └─────────┬──────────────┘  │
                     └────────────────────────────────────────────────┘
                                                    │
                                                    ▼
                                         Upstream pools (any)
```

## 4. Components

### 4.1 Cashu mint

- Built on **`cdk` (Cashu Development Kit)** — actively maintained Rust
  reference. Use `cdk-mintd` as a starting binary or embed `cdk` as a
  library.
- Custom currency unit `TiH` (tebihash): 1 unit = 2^40 hashes ≈ 1.1 TH
  (#90). Vouchers count work, not time; hashrate is TiH/s.
  - Binary fits pool accounting: a difficulty-1 share is 2^32 hashes, so
    1 TiH is exactly 256 difficulty-1 shares and a difficulty-D share is
    D/256 TiH. Cashu's power-of-two denominations are powers of two of
    hashes; the keyset signs 2^0 to 2^40 TiH.
  - 1 TH/s for an hour (the old `THH` unit, 3.6 × 10^15 hashes) is
    ≈ 3,274.18 TiH. Wallets may display THH, PiH (2^10 TiH) or EiH, but
    the token amount is always TiH.
  - Prices are quoted in msat per PiH (2^50 hashes), since one TiH costs
    well under a millisat. The smallest purchase and the default smallest
    redemption are 2^10 TiH = 1 PiH (≈ 0.31 THH): one share at the
    262,144 starting difficulty of pools like F2Pool and OCEAN.
- Sat-equivalent vouchers (§5.2) are still issued as `TiH`-denominated
  tokens; the *redemption mode* is the variable, not the unit. This
  keeps the mint's denomination tree stable.
- Standard NUTs in scope: 00, 01, 02, 03, 04 (mint), 05 (melt), 06, 07–09
  (token state). See §7 for proposed extensions.

### 4.2 Stratum proxy

- **Stratum V1** for MVP — universal pool compatibility.
- **Stratum V2 pools** (upstream, done): a redemption's pool may be
  `stratum2+tcp://host[:port]/<authority key>`. `hashu_proxy::sv2` dials
  it with Noise (checking the key), opens one extended channel per miner
  connection with the redeemer's worker as `user_identity`, and translates
  to and from the SV1 lines the rest of the proxy speaks, using SRI's
  protocol crates (`stratum-core`, not SRI's aggregating translator).
  Seamless switching, crediting and the share audit are unchanged.
- **Stratum V2 miners** (downstream) is next: see issue #53. Job
  declaration stays out of scope.
- Per-connection state: connection ID, hashrate EMA, current upstream
  pool binding, share counter.
- **Operator config: default pool URL + credentials.** All inbound
  hashrate is relayed to this pool whenever no redemption is active.
  This is typically the operator's own mining pool account so they
  earn block rewards from idle hashrate.
- **Active redemption: redirect.** When a redemption is live, Hashu
  drops the upstream connection to the default pool and opens a new
  one to the redeemer's pool with the redeemer's credentials. New jobs
  flow down; share submissions go to the redeemer's pool. On
  redemption end, Hashu reopens the default-pool connection and
  resumes passthrough.
  *Prototype mechanics (seamless switch, the default):* the miner's
  connection to the proxy stays open. The proxy dials the new pool,
  replays the miner's `mining.configure` / `mining.subscribe` and
  authorizes as the route's worker, and once the pool has sent a job it
  cuts over: the miner gets the new pool's `mining.set_difficulty` and
  latest job with `clean_jobs = true`, typically one pool round trip
  after the redemption opens. Extranonces are translated: at subscribe
  the miner is given a 2-byte proxy-owned extranonce1 and a 4-byte
  extranonce2, which the proxy maps into each pool's extranonce2 space
  (`coinb1 ‖ en1_pool` in the job, `en1_miner ‖ en2 ‖ pad` in the
  submit). Shares the miner finds on the previous pool's jobs keep going
  there for 5 s and credit that pool's route. When a pool's extranonce2
  is under 6 bytes the proxy sends `mining.set_extranonce` if the miner
  sent `mining.extranonce.subscribe`; otherwise, or if the new pool won't
  grant the miner's version-rolling mask, it falls back to closing the
  miner's connection so it reconnects onto the new route (the only
  behaviour under `--switch-mode reconnect`). While routed to a
  redemption the proxy rewrites the worker name in `mining.authorize`
  and `mining.submit` to the redeemer's account with the selling mint's
  host as the worker label (`bc1q….mint.hashu.io`, `acct.alice.hashu.io`;
  the redeemer's own label is replaced, and a name with `@` is left as
  typed). On the default pool the miner's own name passes through
  (`alice.rig1`), with `pw=` / `pool=` taken out. If the redeemer's pool is
  unreachable the miner stays on (or falls back to) the default pool for
  60 s.

### 4.3 Voucher accounting

- Source-of-truth ledger for:
  - Issued vouchers (amount, denom, issuance timestamp).
  - Active redemptions (voucher hash → pool URL → start time → progress).
- Redemption progress is updated on every accepted share from the
  Stratum proxy. For sats-equivalent redemptions, the running integral
  is updated whenever (a) a share is accepted or (b) the hashprice
  oracle posts a new tick — whichever is finer.

#### 4.3.1 Stated rig efficiency

The proxy measures work, never power. The operator may state each rig's
efficiency (J/TH, TH = 10^12 hashes) per worker name in the operator GUI
(`/api/rig-efficiency`, saved in `operator-settings.json`); a rig left out
has none and nothing is assumed for it (`hashu_proxy::efficiency`).
The GUI lists one row per worker name: connections authorizing with the
same name (e.g. rentals sharing one pool profile) are summed, with a
`sessions` count.

- **Now** (`GET /v1/hashu/efficiency`, also `efficiency` in
  `/checkout/api/info`): hashrate-weighted J/TH of the rigs filling the
  mine's orders, and the watts they draw. Null unless every measured rig
  has a stated value. Unredeemed vouchers are not mined yet, so this is
  the energy they would take at today's rigs.
- **Delivered** (`delivered_efficiency` in a redemption's progress): each
  credited share counts at its rig's stated J/TH when it was credited, so
  the work at the pool keeps the efficiency of the rigs that mined it.
  Null if any share came from a rig with none. Journaled in
  `rig-efficiency.jsonl`.

Both are labelled `basis: "operator_stated"`: the operator's word, not a
measurement.

### 4.4 Hashprice oracle adapter

- **Default v0: self-derived from Bitcoin chain data via the Blockstream
  Esplora REST API.** Free, public, no auth, no third-party pricing
  dependency. Fits the self-hosted ethos. Operators running their own
  `bitcoind`+`electrs`+`esplora` get fully sovereign pricing.
  Computation:
  ```
  sats / PH / day = 86_400 × 1e15 × Σ(coinbase_sats_i)
                                    ────────────────────────────────
                                    Σ(difficulty_i × 4_295_032_833)
  ```
  averaged over a 24-block window (~4 hours). The coefficient
  `4_295_032_833 ≈ 2^48 / 65_535` is the expected hashes per unit of
  bdiff difficulty. `dt` cancels algebraically, so the formula is
  independent of timestamp jitter and tolerates difficulty adjustments
  mid-window.
- **Optional commercial source: Luxor Hashrate Index API** (paid
  Premium subscription). Configurable for operators who want
  professionally-smoothed data with their own SLA.
- Pull cadence: 5 min for both adapters.
- Cache last N samples; expose interpolated value at arbitrary `t`.
- Pluggable via the `HashpriceOracle` trait — Braiins, Hashrate Index
  GraphQL, or any other source can drop in later.

### 4.5 Lightning node

- **Mainnet.** Buyers pay real sats. The Lightning network is
  independent of the redemption side: `TiH` bought with mainnet sats can
  be redeemed against any pool, Testnet4 pools included.
- Default node: **phoenixd** (ACINQ), the same setup overpay runs
  (`PHOENIXD_URL` or `PHOENIXD_HOSTPORT`, `PHOENIXD_PASSWORD`).
  `hashu_mint::phoenixd::Phoenixd` creates invoices with
  `/createinvoice` and learns of settlement instantly from phoenixd's
  `/websocket` `payment_received` push, with a 5 s poll of
  `/payments/incoming/{hash}` as fallback. It credits the invoiced amount (phoenixd deducts channel-opening fees from
  `receivedSat`). `Phoenixd::connect` refuses a node that isn't on
  mainnet unless `PHOENIXD_CHAIN` says otherwise.
- LND or CLN via gRPC/CLN-gRPC also plug in through `cdk`'s LN backend
  abstraction.
- Holds incoming sats from voucher purchases. **Funds in this wallet
  are operator liability**, not user funds proper — see trust model.
- Mint-only: the node sells `TiH` over bolt11 mint quotes and is never
  used to pay out. `hashu-mint` wraps the node's cdk backend in a
  `TihIssuer` (`payment.rs`), which prices a quote for `N` TiH in sats via
  `MsatPerPihFromHashprice` (`pricing.rs`: msat per PiH = hashprice
  [sats/TH·s] × 1000 × 2^50 / 10^12 × (1 + markup); sats = ⌈N × msat per
  PiH / 1024 / 1000⌉), bills that invoice, and reports the payment back to cdk in
  `TiH`. `add_lightning_issuance` (`lightning.rs`) registers it and
  withdraws bolt11 from the advertised melt methods.

#### 4.5.1 Tether (USDT) payment rail

Buyers can also pay in dollars: **USD -> `TiH` -> hashrate -> BTC**,
with no exchange in the path. The buyer pays USDT, holds `TiH`, and
redeems it as hashrate pointed at their own pool, which pays them in
bitcoin. The mint only receives USDT and never pays anything out, so
a Hashu operator is selling computation, not moving money.

- **Rail: USDT or USDC as an ERC-20 on an EVM chain**, watched over plain
  JSON-RPC (`eth_blockNumber` + `eth_getLogs` for `Transfer` logs into
  the operator's deposit address). One code path covers Ethereum,
  Arbitrum, Plasma and the USDT0 chains. Each coin is its own backend and
  NUT-04 method (`usdt`, `usdc`) with its own chain, so an operator can
  take the coin and chain their buyers prefer. Defaults: USDT on
  **Ethereum mainnet**, USDC on **Base**; Sepolia (test USDT, Circle test
  USDC) is for rehearsals. Open quotes, settlements and the scan
  position persist to `<data-dir>/<method>-quotes.json`.
- **cdk wiring:** `hashu_mint::tether::TetherPayments` is a
  `MintPayment` backend for `(TiH, Custom("usdt"))`. A mint quote is
  requested in `TiH`; a `TihPricer` (shared with the Lightning rail,
  `hashu_mint::pricing`) prices it in micro-USDT. When the transfer
  confirms the backend emits `PaymentReceived` in `TiH`.
- **Matching without per-quote addresses:** the price is rounded up to
  whole cents and a random tag (1 to 9,999 micro-USDT, under one cent)
  makes each open quote's amount unique. A confirmed transfer of
  exactly that amount settles the quote. Transfers that match nothing
  are logged for a manual refund.
- **Quote format:** the quote's `request` is an EIP-681 URI
  (`ethereum:<token>@<chain>/transfer?address=<to>&uint256=<amount>`)
  that wallets can scan; the same fields are spelled out alongside it.
- **Pricing:** `FixedUsdtPrice` for demos, or `SatsToUsdt`, which
  converts the hashprice sats pricer at a BTC/USD rate so both rails
  sell the same hashrate at the same price.
- **Prototype limits:** open quotes live in memory (a restart forgets
  them), the RPC endpoint is trusted, and the BTC/USD rate is operator
  config. A bitcoin-native follow-up is USDT on Lightning via Taproot
  Assets, which would reuse the Lightning rail.

#### 4.5.2 On-chain bitcoin payment rail

`hashu-mint/src/onchain.rs`, NUT-04 method `btc` (named for the currency it
is paid in, like `usdt`/`usdc`; cdk 0.18 reserves `onchain` for NUT-26), on
when the operator
sets `HASHU_ONCHAIN_XPUB` (suppliers set their own xpub at sign-up or on
their dashboard, never on the waitlist).

- **Addresses.** The xpub is the wallet's account key (xpub/ypub/zpub,
  tpub/upub/vpub, or a single-key `wpkh`/`sh(wpkh)`/`pkh`/`tr` descriptor).
  Each quote gets its own receive address `<xpub>/0/i`. The mint holds no
  private key; the coins land in the operator's (or supplier's) wallet.
- **Quote.** Priced in sats by the Lightning rail's pricer (supplier asks
  rounded up to whole sats). `request` is a BIP-21 URI; `extra_json` has
  `address`, `amount_sats`, `amount_btc`, `amount_tih`, `confirmations`,
  `network`, `expiry` (no `amount` key, which cdk would collide with).
  Quotes under `HASHU_ONCHAIN_MIN_SATS` (default 10,000) are refused.
- **Detection** (`hashu-mint/src/cbf.rs`, default `HASHU_ONCHAIN_BACKEND=cbf`).
  A BIP-157/158 light client (the `bip157` crate, kyoto) per network,
  shared by the operator's and suppliers' rails. It downloads headers and
  compact filters, tests each filter against the watched scripts locally
  and fetches a block only on a match, so no peer or server learns which
  addresses are ours. Confirmations come from proof of work; the mempool
  is never watched (no 0-conf). An address is watched before its quote is
  returned; addresses of quotes loaded after a restart trigger a rescan of
  this run's blocks. Saved state (`onchain-cbf-<network>.json`): the last
  ten headers (reorg detection across restarts) and payments found. Reorgs
  drop hits in removed blocks. First run starts at `HASHU_ONCHAIN_CHECKPOINT`
  or at the start of the current difficulty epoch (the mine sells nothing
  older, so no order predates it; at most 2,016 filters to scan; Esplora
  is asked only for the tip and that block's hash). Peers still
  see our IP and which blocks we fetch: pin peers and/or use a SOCKS5 proxy.
  `esplora` keeps the per-address Esplora lookups.
- **Only payments after the order count.** Each quote records the chain
  tip it opened at, and only outputs in later blocks pay it. An older
  payment to the same address (a lost state file, the xpub used before)
  can never settle a new order. No quote opens until the source knows the
  tip (the light client has synced).
- **Payment.** The source reports what each open address received. Outputs
  `confirmations` deep (default 1) and summing to at least the quote
  settle it for the quoted TiH. Several payments sum; overpayment issues
  the quoted TiH and is logged for a manual refund; underpayment waits.
- **No address reuse, and the gap limit.** An address is never handed out
  twice, even if its order was never paid: the first buyer could otherwise
  watch it and see the next buyer's payment (amount, time, inputs). At
  most `HASHU_ONCHAIN_MAX_OPEN` (default 20) quotes wait unpaid at once,
  and an unpaid quote is dropped after expiry plus a 24 h grace. Abandoned
  orders leave gaps; when the longest run of unused addresses reaches 20
  (BIP-44's gap limit) the mine logs a warning to raise the operator
  wallet's gap limit. The mine itself still credits every payment.
- **Epoch branches** (opt-in, `HASHU_ONCHAIN_EPOCH_BRANCHES=true`). Orders
  opened in difficulty epoch N (tip height / 2016) derive `<xpub>/N/i`, so
  nothing on branch N predates height N × 2016: a wallet restoring it scans
  from there, and each epoch's sales land on their own branch. The gap cap
  holds per branch. Stock wallets scan only `/0` and `/1`, so the operator
  imports `wpkh(<xpub>/N/*)` per epoch. Epochs 0 and 1 (young regtest
  chains) are refused because they are the receive and change chains.
- **Closed loop.** Outgoing payment calls are refused: no sats payout.
- **Stock Cashu wallets.** They see a `btc` NUT-04 method they don't
  speak and ignore it, as with `usdt`/`usdc`; the mine's checkout page
  pays it. Vouchers issued are ordinary `tih` proofs.
- **State.** `<data-dir>/onchain-<key id>-quotes.json`, one file per xpub,
  holds the next index, abandoned indexes and open/settled quotes.

### 4.6 Pool routing controller

- Receives "redirect" intents from voucher accounting.
- *Prototype:* dedicated assignment (below) is what ships first: each
  rig serves one order at a time. **Shares by size:** each open order's
  share of the rigs' hashrate is in proportion to its size (hashes
  redeemed in all), so every order moves the same fraction of itself per
  second and splitting an order gains nothing. No order gets more than
  finishes it within five minutes, or its redeemer's rate cap; the rest
  goes to the others. Each connection's hashrate is an EWMA of its
  accepted share work. Free rigs are placed slowest first: an order with
  no rig takes one (oldest first), else the order furthest below its
  share, so small orders run on small rigs with little overshoot. A
  placed rig moves to another order only when that brings both clearly
  closer to their shares, and an order keeps its fastest rig. With more
  orders than rigs, orders take turns: each order's deficit (what its
  share owed it minus what it got, summed over time, at most a turn
  ahead) divided by its target rate says how far behind schedule it
  is. A waiting order borrows a spare rig from an order with two or
  more after ten seconds; an order's only rig moves after a minute
  there to the waiting order furthest behind schedule, if that one is
  further behind by over half a turn; per mint, no more such hand-overs
  a minute than orders waiting, each from the served order furthest
  ahead (four rigs on five orders: each rig stays about four minutes,
  each order waits about one). Equal orders swap
  every minute; a small order beside a big one gets turns about as
  often as its share. On a pool that ignores the starting difficulty
  the proxy asks for (and so floods each new session with easy shares
  until its vardiff climbs), or for a rig that can only move by
  reconnecting, a rig stays five minutes instead. The router polls the ledger
  for new redemptions and wakes on the share crediter's completion
  signal.
- Maintains a per-redemption allocation. Strategy v0: proportional —
  every connected hashrate source contributes a slice weighted by its
  hashrate EMA, so concurrent redemptions progress at roughly equal
  share-rate even if a connection drops.
- Alternative v1 strategy: dedicated assignment (whole connections
  pinned to a single redemption) for lower variance per redemption but
  worse utilization.

### 4.7 Nostr attestation service

The operator holds a long-lived nostr keypair (`npub` published at
startup) that serves as the public identity of the Hashu instance.
Three artifact classes get signed:

- **Operator manifest** (§4.7.1). Binds the nostr identity to the
  current mint keyset.
- **Share commitment tree** (§4.7.2). An append-only Merkle tree of
  PoW share leaves per redemption. Roots are published periodically as
  signed nostr events. The leaves themselves stay private and are
  delivered only to the redeemer.
- **Completion certificate** (§4.7.3). Final signed event committing
  to the terminal root, total difficulty, and integrated value of the
  redemption.

Trust value: turns "trust the operator's database" into "trust the
operator hasn't lost their nostr key AND the upstream pool's records
agree." Redeemers can refute fraudulent claims publicly without ever
disclosing which pool they routed to.

#### 4.7.1 Operator manifest

The nostr identity key and the Cashu mint signing keys are
**separate** — different cryptographic primitives (Schnorr vs. BDHKE),
different rotation cadences, different blast radius on compromise. The
manifest is what binds them.

On first run, and again whenever the mint rotates its keyset, Hashu
publishes a **kind 0 (metadata)** event signed by the operator's nostr
key. The kind 0 `content` is a JSON object combining the standard
nostr profile fields with a namespaced `hashu` object carrying the
machine-readable manifest:

```
{
  "name":    "<operator display name>",
  "about":   "Hashu mint at mint.example.com",
  "nip05":   "operator@example.com",
  "lud16":   "operator@example.com",
  "website": "https://mint.example.com",

  "hashu": {
    "instance_url":     "https://mint.example.com",
    "mint_pubkey_ids":  [
      {"id": "<keyset-id-1>", "status": "active"},
      {"id": "<keyset-id-0>", "status": "retired", "retired_at": <unix>}
    ],
    "supported_units":  ["TiH"],
    "supported_melts":  ["hashrate", "hashrate-sats"],
    "hashprice_oracle": "luxor",
    "manifest_version": 1,
    "issued_at":        <unix>
  }
}
```

Kind 0 is replaceable — only the latest event per pubkey is kept by
relays — so historical attribution is preserved by making
`mint_pubkey_ids` **append-only**: rotated keysets remain listed with
`status: "retired"` rather than being removed. A wallet holding a `TiH`
token issued under a retired keyset can still verify the keyset was
attested by checking the current kind 0. Standard nostr clients render
the profile fields normally and ignore the unknown `hashu` key.

**Operators should dedicate the nostr keypair to their Hashu instance**
rather than reuse a personal nostr identity. Every keyset rotation
rewrites the kind 0 event, so an operator's personal profile would
otherwise become a deployment artifact and any personal display fields
would be subject to whatever the manifest publisher writes. A
Hashu-only npub can also be linked back to a personal identity later
via NIP-39 `i` tags or a co-signed nostr post, without coupling the
two at the key level.

Verifiers — typically wallet software receiving `TiH` tokens — can
fetch the manifest, confirm the issuing mint's keyset ID matches one
the operator has attested to, and treat the nostr npub as the
canonical operator identity. Same pattern as DNSSEC KSK signing ZSKs,
or PGP identity keys signing release keys.

Implementation note: nostr signing is BIP-340 Schnorr over secp256k1
— the same curve we already need for Cashu, so no new cryptographic
dependency. The nostr key is a separate scalar from any mint keyset
key.

#### 4.7.2 Share commitment tree

**Goal: prove the work without leaking customer's worker info.** A redeemer needs to
know that Hashu actually directed hashrate during their redemption
window — not which pool ID was named in Hashu's logs. PoW is
self-validating: anyone with the share preimage can re-hash and check
it against the claimed difficulty target. So the attestation commits
to *PoW solutions*, not to *pool routing*.

Per redemption, Hashu maintains an append-only Merkle tree. Each
accepted share becomes a leaf:

```
leaf_i = SHA256(
    u32_be(len(share_preimage_i)) ||   // length prefix to disambiguate
    share_preimage_i               ||   // bytes that hash to the share
    u32_be(target_bits_i)          ||   // claimed share difficulty
    u32_be(ntime_i)                ||   // share timestamp from header
    u64_be(seq_i)                       // monotonic per-redemption counter
)
```

The u32 length prefix on `share_preimage` removes ambiguity at the
variable/fixed-width boundary (otherwise a longer preimage could
collide with a shorter one plus differing trailing fields).

Notably absent from the leaf: pool URL, worker name, redeemer
identity. The leaf is fully self-contained PoW evidence.

Inner nodes use `SHA256(left || right)`. Odd nodes at any level are
promoted unchanged to the next level (RFC 6962 / Certificate
Transparency style), avoiding the duplicate-last-leaf second-preimage
issue from Bitcoin's Merkle scheme. Inclusion proofs are O(log n) in
size and O(log n) to verify.

**Public stream (signed by operator npub):** at a configurable cadence
(default: every 1024 leaves OR every 5 minutes, whichever comes first),
Hashu publishes a signed nostr event:

```
{
  "redemption_id": "<opaque random id>",
  "root":          "<merkle root hex>",
  "leaf_count":    <int, monotonically increasing>,
  "first_seq":     <int>,
  "last_seq":      <int>,
  "wall_ts":       <unix>
}
```

The `redemption_id` is a Hashu-internal opaque handle. Redeemers can
keep it private (and thus unlinkable) or publish it to assert claims.
The roots are non-replaceable so the chain of commitments is durable.

**Private stream (delivered to redeemer only):** at any point during or
after the redemption, Hashu hands the redeemer the leaves themselves
(preimages, difficulties, timestamps, sequence numbers) over an
authenticated channel — typically encrypted to the redeemer's nostr
pubkey via NIP-44, or returned in the melt response if the redeemer
provides a delivery pubkey.

**Verification by the redeemer:**

1. Re-derive each `leaf_i` from preimage + difficulty + ntime + seq;
   verify Merkle inclusion against the published roots.
2. Re-hash each `share_preimage_i`; verify `hash ≤ target_bits_i`.
3. Cross-reference the share set against the redeemer's pool's
   reported share submissions for their account during the window.
   Each accepted share at the pool must have a matching leaf in the
   tree (modulo a configured tolerance for share rejection variance).

**Privacy properties:**

- Public observers see a stream of roots and counts. They learn that
  *some* redemption is being fulfilled but learn nothing about the
  pool, the redeemer, or even individual share data.
- The pool sees normal share submissions on the redeemer's account,
  with no Hashu-specific marker.
- Only the redeemer (holding both the leaves and their pool's records)
  can link the two.

**Caveat — block discovery is the one leak.** If a share happens to
solve a block, it gets published on chain, including the pool's
coinbase payout address. A public observer can then check whether the
block hash appears as a leaf in any nearby Hashu commitment, and
confirm Hashu was directing at that pool *for that block leaf*. Most
shares never become blocks, so the routing privacy holds for
near-totality of share traffic. We do not mitigate this further in v0;
a redeemer who needs absolute pool-routing privacy must accept losing
attestation, or use an oblivious pool-routing layer outside Hashu.

#### 4.7.3 Completion certificate

At redemption end Hashu publishes a final signed nostr event:

```
{
  "redemption_id":       "<opaque>",
  "final_root":          "<terminal merkle root>",
  "final_leaf_count":    <int>,
  "total_difficulty":    "<sum of share targets>",
  "integrated_value":    "<sats, computed from oracle>",
  "oracle_samples_root": "<merkle root over hashprice ticks>",
  "start_ts":            <unix>,
  "end_ts":              <unix>,
  "outcome":             "completed" | "partial-reissued"
}
```

No pool URL. No worker name. The `oracle_samples_root` commits to the
hashprice tick stream consumed by the integral, so a redeemer can
audit the integration if Hashu later publishes the tick log.

#### 4.7.4 Mint reliability record

A mint's history of delivering what it sold is what the secondary market
prices, and it cannot be backfilled, so every mint publishes it from the
first hour it runs (issue #109). Each UTC hour the daemon was up, every
mint it serves (the operator's and each supplier's, each under its own
**receipt key**, a Nostr keypair in `reliability/receipt.nsec` that is
never rotated) signs one **regular** Nostr event, kind `8333`, tagged
`t=hashu-reliability`, `u=<mint url>`, `hour=<unix start>`. Its content:

```
{ "v": 1, "mint": "https://mint.example", "hour": 1795000000,
  "shares": 812, "difficulty": 2.1e8, "work_tih": 820312.5,
  "top": [ { "header": "<80-byte header hex>", "hash": "<hex>",
             "difficulty": 4.2e6, "block": false }, … 16 hardest ],
  "blocks": [ "<hash>", … every block-solving share ],
  "redemptions": { "opened": 2, "completed": 1, "settled": 0, "open": 1,
                   "stalled": 0, "finished_quoted_tih": 1024,
                   "finished_delivered_tih": 1024,
                   "minutes_to_finish_median": 41,
                   "minutes_to_finish_worst": 41 },
  "uptime_s": 3600, "hashrate_ths": 1.2 }
```

- **Top 16 shares:** anyone hashes each header and checks the difficulty
  and whether it met its own nBits (a block). The hardest of N shares at
  difficulty D is expected near N·D, which bounds the self-reported work.
- **Blocks are always published.** No operator or redeemer setting drops
  a share, since a missing block would look like withholding.
- **Nothing identifies a redeemer:** no redemption id, pool, worker.
- **Uptime:** an hour the daemon was down has no event, and nobody can
  add one later (the timestamp would be late).
- **OpenTimestamps:** the event id (SHA-256 over the signed event) is
  submitted to the configured calendars; the `.ots` proof is upgraded
  when a calendar commits it to Bitcoin, usually within a few hours.
- **Key document:** `{mint, pubkey, keysets, created_at}`, also
  timestamped, so the receipt key's age is provable.

Served by each mint (CORS open): `GET /v1/hashu/reliability` (index:
pubkey, relays, totals, newest hours), `/v1/hashu/reliability/{hour}`
(the event), `/v1/hashu/reliability/{hour}.ots`, `/v1/hashu/reliability/key`
(+ `key.ots`), and `/reliability/`, a page that checks signature, shares
and timestamp in the browser (block headers from mempool.space).

#### 4.7.5 Mint discovery (NIP-87)

Every mint with a public URL announces itself on Nostr (issue #116) with
an addressable **kind 38172** Cashu mint event, signed by the same receipt
key as its reliability record, so the listing and the record are one
identity that survives losing the domain. Tags: `d=<NUT-06 mint pubkey>`
(the URL if it has none), `u=<mint url>`, `nuts=1,2,3,…`, `n=mainnet`
(`regtest` with fake Lightning), plus Hashu's `unit=tih`, `t=hashu` and a
NIP-31 `alt`. `content` is kind-0 style metadata (name, about, website).
A mint served over Tor (its NUT-06 `urls` list `http://<key>.onion`) adds
one more `u` tag per onion, after the clearnet one (clients that read a
single `u` keep the clearnet URL), and its kind 0 profile gets an extra
`onion` key. No NIP standardises an onion field yet; website and NIP-05
stay clearnet.

The operator's receipt key also publishes a **kind 38000** recommendation
of each supplier mint it hosts (`k=38172`, `d`, `u`, and an `a` pointer to
that mint's announcement), so a client that trusts the operator finds the
suppliers.

The receipt npub is listed in each mint's NUT-06 `contact` as
`{"method": "nostr", "info": "npub1…"}`. Events are re-signed only when
their content changes (new URL, NUTs, pubkey), retried every 30 minutes
until a relay takes them, and re-posted weekly. The reliability index
(`/v1/hashu/reliability`) includes the signed announcement and the relays
holding it. Relays come from `HASHU_NOSTR_RELAYS`; with none, nothing is
posted.

The same receipt key publishes each mint's **kind 0 profile** (NIP-01
metadata) so ordinary Nostr clients show the mint: `name`/`display_name`,
`about` (NUT-06 description plus a link to `/reliability/`), `picture`
(NUT-06 `icon_url`, else Hashu's mark at `/nostr/avatar.png`), `website`
(mint URL), `nip05` = `_@<mint host>` and NIP-24 `bot: true`. The mint
answers NIP-05 at `/.well-known/nostr.json` (`_` → receipt pubkey, plus
its relays, with CORS).

**Tips.** Hashu is open source, and tips support its development. The
operator's profile has `lud16 = tips@<mint host>` (`HASHU_TIPS=on`, with
phoenixd and a public https URL): LUD-16 at `/.well-known/lnurlp/tips`,
LUD-06 callback at `/lnurlp/tips/callback`, NIP-57 `allowsNostr` with the
receipt key as `nostrPubkey`. Zap invoices commit to the zap request;
once phoenixd reports one paid, the receipt key signs a kind 9735 zap
receipt and posts it to the request's relays and the mint's. A tip is a
plain phoenixd invoice outside cdk's quotes, so it never issues vouchers.
`HASHU_TIPS` may instead name an external Lightning address/LNURL, or
`off`. A supplier mint's profile takes tips at the supplier's own `lnurl`
(`lud16` for an address, `lud06` otherwise); zaps there work only if that
endpoint supports NIP-57. `about` says where tips go and that a tip buys
no vouchers. Re-signed and re-posted like the announcement; listed in the reliability
index under `profile`. This is separate from the `hashu manifest` kind 0
of §4.7.1, which is signed by the `hashu init` key, not the receipt key.

## 5. Voucher types & lifecycle

### 5.1 Hash voucher (denomination: `TiH`)

```
Mint:
    Buyer ──▶ POST /v1/mint/quote/bolt11 { unit:"TiH", amount: N }
    Mint  ──▶ { quote_id, invoice }   // invoice priced via hashprice oracle
    Buyer ──▶ pays invoice
    Buyer ──▶ POST /v1/mint/bolt11 { quote_id, blinded_messages }
    Mint  ──▶ blinded signatures      // standard NUT-04

Redeem (custom melt method "hashrate"):
    Holder ──▶ POST /v1/melt/quote/hashrate { unit:"TiH", proofs, pool_url, worker_name }
    Mint   ──▶ verifies proofs, schedules redemption, returns redemption_id
    Proxy  ──▶ binds pool_url to a slice of connected hashrate
    Proxy  ──▶ logs accepted shares against redemption_id
    Mint   ──▶ marks redemption complete when Σ share difficulty × 2^32 ≥ N · 2^40
```

The melt quote's `amount` is the redemption floor (`min_tih`) and its
`fee_reserve` is the rest of `N`, so the holder's wallet sends NUT-08 blank
outputs for the refundable part. If delivery stops, the operator *settles*
the redemption (`POST /redemptions/{id}/settle` on the control API): the
mint reports `total_spent = max(floor, ⌈delivered TiH⌉)` and cdk signs the
blanks for the remainder in power-of-two denominations. The holder gets
fresh, unlinkable `TiH` back and can redeem it later. Design and later
phases (automatic stall detection, finalizer, checkout change): issue #44.

Pricing at mint time: `invoice_msat = ⌈N · msat_per_pih / 1024⌉`, with
`msat_per_pih` from hashprice_now plus the operator's markup.
Buyer is locking in *today's* hashprice for *future* hashrate-time —
this is the product's economic primitive.

### 5.2 Sats-equivalent redemption (same `TiH` token, different melt method)

Hashrate is directed at the **redeemer's chosen pool** until cumulative
*expected* revenue (∫ hashprice(t) · hashrate(t) dt) reaches the
voucher's declared sat value. The redeemer's pool pays them in BTC
out-of-band as normal; Hashu provides only the routing and a
nostr-signed completion certificate (§4.7). Hashu does **not** run a
pool and does not custody the mined sats.

```
Redeem (melt method "hashrate-sats"):
    Holder ──▶ POST /v1/melt/quote/hashrate-sats { proofs, pool_url, target_sats }
    Mint   ──▶ converts proofs → sat-equivalent at current hashprice,
               verifies target_sats ≤ converted amount,
               schedules redemption
    Proxy  ──▶ routes hashrate, accumulates ∫ hashprice·hashrate dt
    Mint   ──▶ marks redemption complete when integral ≥ target_sats
```

## 6. Trust model

This is **a custodial mint** like every Cashu mint today. Trust
assumptions:

1. **Buyer trusts mint to redeem** — same as any Cashu mint.
2. **Buyer trusts operator to actually route hashrate** during
   redemption (rather than fabricating shares or routing to a sham
   pool). Mitigation: nostr-signed share receipts (§4.7) the redeemer
   can verify against the upstream pool's reported share submissions.
3. **All parties trust the hashprice oracle.** Mitigation: include
   oracle samples in nostr completion certificates; allow
   operator-pluggable oracle so disputes don't require trusting Luxor
   specifically.

The operator's relationship with whoever provides the underlying
hashrate (NiceHash account, co-op partners, owned ASICs) is **outside
this trust model** — Hashu does not mediate it.

Hashu is **not trustless**. It's a Chaumian mint with extra plumbing.
The right comparison is Fedimint/Cashu mints, not a DEX.

## 7. Cashu NUT extensions

Two custom melt methods:

| Method            | Purpose                                       | Spec status |
| ----------------- | --------------------------------------------- | ----------- |
| `hashrate`        | Redeem `TiH` for routed hashrate-time.        | Hashu-local; propose as NUT extension once stable. |
| `hashrate-sats`   | Redeem `TiH` for routed-until-N-sats.         | Same.       |

Both follow NUT-05's quote/melt request structure but replace the
BOLT11 invoice field with a `{pool_url, worker_name, target}` payload
and replace settlement-by-payment with settlement-by-share-accumulation.

`TiH` as a custom unit needs no new NUT — Cashu already supports
arbitrary `unit` strings in NUT-04/05; clients just need to display it.

## 8. Prior art

The share-commitment tree (§4.7.2) is the load-bearing novel piece. Adjacent
work to position against:

- **SMARTPOOL** (Luu et al., USENIX Security 2017,
  [eprint.iacr.org/2017/019](https://eprint.iacr.org/2017/019)) — augmented
  Merkle tree of shares with probabilistic on-chain verification. Closest
  cryptographic ancestor. **Inverted trust direction:** SMARTPOOL lets a
  pool verify a miner; Hashu lets a *buyer* verify a *seller*.
- **Hashpool / eHash** ([github.com/vnprc/hashpool](https://github.com/vnprc/hashpool))
  — Cashu-meets-mining, but tokens represent a miner's PPLNS claim against a
  pool, not a buyer's claim on delivered hashrate. No share-tree commitment
  or operator-signed root; trust still routes through the mint.
- **Fedimint federated-pool proposal
  ([#1504](https://github.com/fedimint/fedimint/discussions/1504))** —
  blind-signed shares plus per-epoch Proof-of-Liabilities. Same primitive
  family (blind sigs over share commitments) but stops at PoL and addresses
  miners, not external hashrate buyers.

What we are not doing that others do:

- **Hashrate DLCs** (Suredbits, Atomic Finance) attest *aggregate network
  hashrate* via header oracles. Different problem: price exposure, not
  per-seller delivery.
- **OCEAN DATUM** sends Merkle branches miner→pool to keep templates
  private from the pool. Opposite direction from Hashu.
- **Non-outsourceable puzzles** (Miller et al., CCS 2015) try to *prevent*
  outsourcing. Hashu attests *to* it.

What does not exist (as of this writing):

- No public hashrate marketplace (NiceHash, Mining Rig Rentals, Luxor,
  Braiins) publishes cryptographic commitments to per-order share
  preimages — only dashboard accounting.
- Stratum V2 / SRI specifies no share-attestation primitive; the security
  layer is Noise/AEAD only.
- No NIP covers PoW share receipts.
- No Cashu NUT or Fedimint module bundles a signed Merkle-of-shares with
  ecash redemption.

The combination *(buyer-chosen pool + Cashu redemption + signed Merkle of
share preimages + nostr publication + private NIP-44 leaf delivery)*
appears to be unclaimed.

## 9. Open questions

Resolved 2026-05-07:
- ~~Q1 — sats-equivalent semantics:~~ **(a)** redeemer's chosen pool;
  Hashu does not run a pool.
- ~~Q2 — idle-time hashrate destination:~~ **operator's configured
  default pool**.
- ~~Q3 — redirect compensation:~~ **out of scope.** Hashu is
  self-hosted; the operator's relationship with their hashrate source
  is managed outside Hashu.
- ~~Q4 — redemption SLA:~~ on proxy outage or unfillable redemption,
  the unredeemed portion of `TiH` is **re-issued as fresh blinded
  signatures back to the holder**. Holder can re-redeem or hold.
- ~~Q7 — miner registration UX:~~ **out of scope** (no third-party
  miners connect to a stranger's Hashu under this model).

Open:
- **Q5** — Minimum redemption granularity. Work is credited one accepted
  share at a time (D / 256 TiH at difficulty D), so a redemption smaller
  than one share at the redeemer's pool difficulty is overfilled by the
  supplier. Default floor: 1 PiH, one share at difficulty 262,144.
- **Q6** — Pool URL allowlist vs. open routing. Open is more
  censorship-resistant but exposes operators to pools that blacklist
  proxies. Likely answer: open by default, operator-pluggable denylist.

## 10. Phased roadmap

**Phase 0 — Skeleton**
- Rust workspace: `hashu-mint`, `hashu-proxy`, `hashu-core`, `hashu-cli`.
- Pull `cdk` as dep, stub `TiH` unit.
- Stub Stratum V1 listener that just echoes shares to a hardcoded pool.

**Phase 1 — Th-hour MVP**
- `hashrate` melt method, real share-counted redemption.
- Luxor oracle adapter. (or point to esplora instance/node)
- Nostr operator manifest published at startup; re-published on
  keyset rotation.
- Per-share nostr receipts and end-of-redemption completion
  certificate.
- Single-miner, single-redemption happy path end-to-end.

**Phase 2 — Concurrent redemptions + UX**
- Multiple concurrent redemptions, proportional routing.
- Web UI for buyers (mint, view balance, redeem).
- Operator dashboard (default pool config, active redemptions, hashrate
  inflow, mint balance).

**Phase 3 — Sats-equivalent + secondary market**
- `hashrate-sats` melt method.
- Public token spec so other wallets can hold `TiH`.

**Phase 4 — Stratum V2**
- Migrate proxy to SRI; expose V2 endpoint alongside V1.
- Job declaration mode for finer routing control.



