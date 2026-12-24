# Point a Bitaxe at Hashu

Any Bitaxe (or NerdQaxe, or other AxeOS / ESP-Miner device) can mine
through Hashu with one fixed endpoint. You keep mining for yourself on
your usual pool; while someone redeems TiH, the proxy borrows your
hashrate for them and then sends it straight back.

## AxeOS settings

| Field | Value |
|---|---|
| Stratum URL | `mint.hashu.io` |
| Port | `3335` |
| User | `<your BTC address>.<device name>` (e.g. `bc1q….bitaxe1`) |
| Password | `x` |

That's it. With a Bitcoin address as the user, your hashrate goes to
**solo.ckpool.org** under your own address while nobody is redeeming, the
same as pointing the Bitaxe at solo.ckpool.org directly.

### Another home pool

Name it in the password with `pool=`:

| Home pool | Password |
|---|---|
| Public Pool | `pool=public-pool.io:21496` |
| CKPool solo, EU | `pool=eusolo.ckpool.org:3333` |
| OCEAN | `pool=mine.ocean.xyz:3334` |
| Braiins (your account as the user) | `pool=stratum.braiins.com:3333` |

Other password options still work and are passed to your pool, e.g.
`d=512,pool=public-pool.io:21496`. The proxy only dials pools on its
allow-list (`HASHU_HOME_POOLS`); any other `pool=` is ignored and logged.

A user that isn't a Bitcoin address and has no `pool=` idles on the
operator's default pool (`HASHU_UPSTREAM`), with its user passed through,
so it must be valid there.

### One rule for every rig

Where a rig idles and whose orders it fills are separate settings, and
they are the same for every rig on the port, the operator's included:

| Field | Value |
|---|---|
| User | what your idle pool expects (Braiins `account.worker`, ckpool `address.worker`) |
| Password | `pool=host:port[,pw=secret][,d=…]` |

- **Idle pool:** `pool=` if its host is allowed, else solo.ckpool.org for a
  mainnet address user, else the operator's default pool.
- **Orders:** `pw=` with the operator's secret makes the rig one of the
  mint's own, whatever its user is; a registered supplier's secret on
  `<name>.<rig>` makes it that supplier's (see below). Without either it is
  never borrowed on a mint that names its own rigs.

`pool=` and `pw=` are never sent to any pool.

## What happens to your hashrate

1. **Idle.** Your shares go to your home pool, under your user. Anything
   you find there is yours.
2. **Borrowed** (only on a proxy that doesn't name its own rigs, or
   once you have your own mint). When a TiH redemption needs hashrate, the proxy moves your
   connection to the redeemer's pool without reconnecting the Bitaxe
   (same socket, a new clean job). Your shares there count towards the
   redemption, and the work is tallied under your address.
3. **Back home.** When the redemption fills (or the redeemer's pool is
   unreachable), you go straight back to your home pool.

Small miners get small orders first (size matching, PR #60), so a 1 TH/s
Bitaxe is not parked on a 3,000,000 TiH order.

## Checking your contribution

The operator sees `GET https://mint.hashu.io/operator/suppliers` (behind
the operator password; not on the public `/control/status`): per address,
the live connections, hashrate, home pool and `delivered_tih` (work
delivered to redemptions since the proxy started).

## For operators

| Variable | Default | Meaning |
|---|---|---|
| `HASHU_HOME_SOLO_UPSTREAM` | `solo.ckpool.org:3333` | Solo pool for address users; `off` turns address detection off |
| `HASHU_HOME_POOLS` | ckpool solo (3 regions), public-pool.io, Braiins, OCEAN | Hosts allowed in `pool=` |
| `HASHU_HOME_POOLS_OFF` | `false` | `true` restores the old behaviour: everyone idles on `HASHU_UPSTREAM` |
| `HASHU_OPERATOR_SECRET_SHA256` | unset | SHA-256 hex of your rig secret (`printf %s "$SECRET" \| sha256sum`). Rigs with `pw=$SECRET` in their password are your own, whatever their user: only they are borrowed for this mint's redemptions, other rigs stay where they idle. Unset: any rig may be borrowed |
| `HASHU_OPERATOR_WORKER` | unset | **Deprecated**: the user prefix of your rigs (`<it>.<rig>`). A name alone no longer makes a rig yours (anyone can pick it): rigs need `pw=` with `HASHU_OPERATOR_SECRET_SHA256`'s secret. Set without the secret, no rig is borrowed |

On `mint.hashu.io`, which is reserved for Hashu's own hashrate, set
`HASHU_OPERATOR_SECRET_SHA256`: a stranger's Bitaxe then mines to its home
pool through the proxy and is not borrowed until it has its own mint
(`<name>.hashu.io`, see below). Changing the default pool then needs
no change to your rigs' identity: only their user changes, and only if the
new pool demands it. MRR rentals take `pw=<secret>` in the rental's pool
password.

With home pools on, a new connection waits up to 2 s for the miner's
`mining.authorize` before the proxy dials a pool. ESP-Miner sends
configure, subscribe and authorize back to back, so this is one round
trip in practice. Firmware that waits for the subscribe answer first is
placed on the default pool after 2 s (which may refuse an address user);
its home pool is used from its next redemption on.

Not done yet: paying suppliers for borrowed work. `delivered_tih` is the
number a payout would be based on.

## Registered suppliers (your own mint)

A registered supplier `alice` has their own mint at
`alice.<supplier domain>` (e.g. `alice.hashu.io`, set by
`HASHU_SUPPLIER_DOMAIN`; without it `alice.<mint host>`), with its own
keys, served by the same process as the operator's mint. Names the
operator needs (`app`, `www`, `mint`, `api`, `pool`, `wallet`, ...) and
lookalikes (anything with `hashu`, `admin`, `support`, ...) are reserved.
A mint registered before the supplier domain was set keeps answering at
its old `alice.mint.hashu.io` host too. Alice proves each rig belongs to her with a secret:

| AxeOS field | Value |
|---|---|
| User | `<name>.<rig>`, e.g. `alice.rig1` |
| Password | `pw=<your secret>,pool=public-pool.io:21496` |

Orders bought from Alice's mint are filled only by rigs that log in as
`alice.*` with the right `pw=`. Each rig serves one order at a time, and
spare rigs join an order already being filled, so a large order on one
invoice spreads over all of Alice's free rigs. `pw=` is never sent to any
pool. A registered name with a wrong or missing secret is refused; a
supplier rig with no home pool idles on the operator's default pool.

### Sign up

Open `https://mint.hashu.io/join/`, pick a name, and enter where buyers pay:
a Lightning address, or your own LNURL-pay endpoint if you run your own
node (an `lnurl1…` code, an `lnurlp://` link or its `https://` URL, on a
public domain name). Then your ask (whole sats per EiH, i.e. per 2^20 TiH; about 640 is 2 sats
per TH-hour, and the page shows the sats per TH/s per day equivalent) and your horizon. The page checks the
endpoint can be invoiced and supports payment verification (LUD-21
`verify`; not every provider has it, and the page says so if yours
doesn't), then shows your
worker secret once and the AxeOS settings above. Your mint is live at
`https://<name>.hashu.io` immediately.

### Selling

- Buyers mint TiH from your mint over Lightning with any Cashu wallet.
  Each sale is an invoice from **your** wallet (LNURL-pay), and your mint
  issues TiH once your wallet's `verify` URL reports it paid. Hashu never
  holds the payment.
- What's for sale: `measured hashrate of your verified rigs × horizon −
  TiH your mint already owes`, in TiH (a 1.2 TH/s Bitaxe over 24 h is
  ≈ 94,000 TiH). The smallest sale is 1,024 TiH (1 PiH), so a Bitaxe sells
  something even at the shortest horizon ("owes" counts TiH in circulation
  plus open redemptions). The horizon is yours to choose, 1 hour or more (default 24). With no rigs
  online your mint is sold out.
- Melting TiH on your mint (method `hashrate`) opens a redemption only your
  rigs fill.
- Your mint's page (`/`) shows ask, TiH for sale and TH/s online; open
  **Supplier settings** with your dashboard key to change ask, horizon or
  where buyers pay (`lnurl`; `GET`/`POST /api/settings`, header `X-Hashu-Key`).

Sign-up is limited to 10 new names per hour per proxy. A buy and redeem
page on supplier mints and NWC as a second payment option come next.

Suppliers are kept in a JSON file (`HASHU_SUPPLIERS_FILE`), written by
sign-up and re-read when it changes (operators can also edit it by hand);
only the SHA-256 of each secret is stored. Without the setting, sign-up is
closed:

```json
{ "suppliers": { "alice": { "secret_sha256": "<sha256 hex of the secret>" } } }
```

`printf %s "$SECRET" | sha256sum` gives the hash. A supplier's mint lives
in `<data-dir>/mints/<name>/` (seed and database; back up the seed) and is
started on the next request after the name is added. It needs
`HASHU_MINT_URL` (supplier mints are named under its host) and a wildcard
DNS record `*.<mint host>`. The bundled Caddy gets each supplier's
certificate on first visit, asking the mint's `GET /tls-ask?domain=` first,
which answers 200 only for registered names. Names are 3 to 32
lowercase letters, digits and hyphens. For testing, `POST /redemptions` on
the control API (with `--control-allow-open`) takes `"supplier": "alice"`.
