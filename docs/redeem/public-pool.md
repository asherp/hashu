# Redeem at public-pool.io

[public-pool.io](https://web.public-pool.io) is an open-source solo pool
with no account: your username is your Bitcoin address, and a found block
pays that address.

| Field | Value |
|---|---|
| Pool URL | `stratum+ssl://public-pool.io:4333` (TLS) |
| Worker name | `<your BTC address>.hashu` **(unverified: `.worker` suffix handling)** |
| Worker password | `x` |

`stratum+tcp://public-pool.io:3333` (the port web.public-pool.io lists)
and the older `:21496` still answer, but are not encrypted. The TLS port
passed the mine's pool check (certificate verified) on 1 Dec 2026.
public-pool.io also runs Stratum V2 on `:23330` and a PPLNS (shared
payout) pool on `:13333` / `:14333` (TLS); the URL above is the solo pool.

Source: web.public-pool.io runtime config, checked 1 Dec 2026.

## Check it arrived

Open `https://web.public-pool.io/#/app/<your BTC address>`; the `hashu`
worker shows with its hashrate and best difficulty. The same data is at
`https://public-pool.io:40557/api/client/<your BTC address>`, which the
wallet's public-pool card reads.

Like [solo.ckpool.org](ckpool-solo.md), this is a lottery at TiH scale.
