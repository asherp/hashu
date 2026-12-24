# Redeeming TiH at your pool

A Hashu token holds TiH (tebihash: 1 TiH is 2^40 hashes, exactly 256
difficulty-1 shares; 1 TH/s for one hour is about 3,274 TiH).
Redeeming it points the mint's miners at **your** pool, under **your**
worker name, until that much work has been delivered. Your pool then pays
you for the work the way it pays any miner.

This page covers what every pool has in common. Pick your pool below for
the exact values to type in.

| Pool | Account needed | Username you give Hashu | Encrypted link |
|---|---|---|---|
| [OCEAN](ocean.md) | No | BTC address (+ `.worker`) | No published TLS endpoint |
| [Braiins Pool](braiins.md) | Yes | `account.worker` | **Yes**: TLS (`:3443`) or Stratum V2 |
| [ViaBTC](viabtc.md) | Yes, for payouts | `account.worker` | No (its `:443` is plain TCP) |
| [F2Pool](f2pool.md) | Yes | `account.worker` | TLS endpoint listed, certificate unverified |
| [Foundry USA](foundry.md) | Yes, institutional | `account.worker` | Ask Foundry |
| [solo.ckpool.org](ckpool-solo.md) | No | BTC address (+ `.worker`) | No |
| [public-pool.io](public-pool.md) | No | BTC address (+ `.worker`) | No published TLS endpoint |
| [Rigly Block Party](rigly-block-party.md) | No | Rigly's address `.` your BTC address | No |

## What you supply

The checkout page (`/checkout/` on the mint, for example
<https://mint.hashu.io/checkout/>) asks for four things. A Cashu wallet that
melts with the `hashrate` method sends the same fields as JSON:
`{"pool_url", "worker_name", "worker_password"?, "amount_tih"}`.
Optionally add `"fallback_pools"`: up to three backup pools, each
`{"pool_url", "worker_name", "worker_password"?}`.

| Field | What Hashu accepts | Notes |
|---|---|---|
| Token | a `cashuB…` token, pasted or scanned | Links like `cashu:…` work too. |
| Pool URL | `stratum+ssl://host:port`, `stratum2+tcp://host[:port]/<key>` or `stratum+tcp://host:port` | **Must have a port** (optional for Stratum V2). See the note below. |
| Worker name | any non-empty string | Sent to your pool in `mining.authorize` in place of the miner's own name. This is how the pool knows the work is yours. |
| Worker password | optional, defaults to `x` | Only matters if your pool checks it. |
| Backup pool | optional: URL, worker name and password | Used when your pool can't be reached, refuses the worker, drops the connection or rejects 10 shares in a row. The miners go back to your pool when it answers again (it is retried after 60 s). Work on the backup fills the same redemption. |

> **Prefer an encrypted pool URL.** Plain `stratum+tcp://` is readable and
> redirectable by anyone on the network path: an attacker posing as the
> pool takes your shares ([Braiins,
> 2026-11-25](https://braiins.com/blog/bitcoin-hashrate-hijacking-unencrypted-stratum-v1)).
> The proxy dials `stratum+ssl://` pools over TLS and checks the pool's
> certificate against the public CA roots, and `stratum2+tcp://` pools over
> Stratum V2, pinned to the authority key in the URL. A pool with a
> self-signed or expired certificate fails the handshake.
>
> **The pool is tested before you pay.** The wallet and the checkout page
> ask the mint to connect to your pool and log in your worker
> (`POST /checkout/api/pool-check`). You see whether it connected, whether
> the pool accepted the worker, and a warning if the link is not encrypted,
> before any hashes are spent. Some pools (F2Pool, ViaBTC) accept any worker
> name, so a typo there still passes. A mint run with
> `HASHU_ENCRYPTED_POOLS_ONLY=true` refuses plain pools outright.
>
> A mine may redeem only to listed pools (`HASHU_REDEEM_POOLS`, shown as
> `redeem_pools` in `/checkout/api/info`). Usually that's the pools in
> these guides. For another pool, message the mine.
>
> The mint refuses a URL without a port, with a path, or with another
> scheme when you ask for a quote, before you pay anything.

The redemption must be at least the mint's minimum (`min_redeem_tih`, shown
by `GET /checkout/api/info`; 1,024 TiH (1 PiH), about 0.31 TH-hours, by default).

## What happens next

1. The mint burns your token and opens a redemption. If another redemption
   is running, yours queues behind it (oldest first).
2. The proxy disconnects its miners; when they reconnect, it sends them to
   your pool with your worker name.
3. Each share **your pool accepts** counts its difficulty × 2^32 hashes
   toward your TiH. Shares your pool rejects count for nothing.
4. When the TiH is delivered, miners go back to the operator's pool and the
   redemption shows as paid.

If your pool can't be reached, the proxy sends the miners back to the
default pool for 60 s and then tries yours again. Nothing is credited
while they are away.

## How to check the hashrate arrived

- **On the checkout page.** After you redeem, the "Hashrate delivered to
  your pool" chart shows TiH delivered against the target, with an ETA.
  The same data is at `GET /checkout/api/redemption/{id}`.
- **On your pool.** Look for the worker name you entered. Pool dashboards
  average over 5 to 60 minutes, so expect the worker to appear a few
  minutes after the chart starts moving, and the hashrate to look low at
  first.
- **Proof of work, independently.** The mint operator can serve a Merkle
  root and per-share inclusion proofs for your redemption
  (`/redemptions/{id}/root`, `/redemptions/{id}/proof/{n}`); see the
  README's "Share audit" section.

## How much will I earn?

Whatever your pool pays for that much work, minus its fee. At current
hashprice the minimum redemption (1,024 TiH) is worth about a sat, so mind your pool's
**minimum payout**: small redemptions may sit in your pool balance until it
crosses the threshold. Pools with Lightning payouts (OCEAN, Braiins) suit
small amounts best. Solo pools pay only if a block is found, which for a
few thousand TiH almost never happens.

## About the pool details in these guides

Hashu's own behaviour (fields, TCP-only, crediting) is from the code. Pool
endpoints, username rules and payout terms come from the pools' docs and a
third-party endpoint survey (D-Central, probed July 2026), and pools change
them. Anything we could not confirm is marked **(unverified)**. Check your
pool's own setup page before redeeming a large amount.
