# Deploy a Hashu mint

Anyone can run their own Hashu mint with this directory and a `.env` file:
nothing in the code, compose file, Caddyfile or images defaults to a
particular operator's domain, pool, wallet or account. The examples below
use `mint.hashu.io`, the project's own deployment; substitute yours.

Runs the whole Hashu node on one internet-facing machine with Docker
Compose: `hashu mint run` (mint, Lightning + Tether rails, Stratum proxy,
control API and operator GUI), a mainnet **phoenixd** for Lightning, and
**Caddy** for TLS.

Moving it to a DigitalOcean droplet (sizing, cloud firewall, DNS, moving the
mint and phoenixd state): see [DIGITALOCEAN.md](DIGITALOCEAN.md).

```
                internet
   wallets ──https──┐        miners ──stratum+tcp:3335──┐
                    │                            ┌──────▼───────┐
                    │                            │    relay     │ holds miners
                    │                            └──────┬───────┘ across deploys
                    ▼                                   ▼ :3333
             ┌────────────┐  :8085 mint API     ┌──────────────┐  ──► redeemer's pool
             │   Caddy    │ ──────────────────► │    hashu     │  ──► default pool
             │  80 / 443  │  :3334 /operator/   │  mint run    │
             └────────────┘   (login)           └──────┬───────┘
                                                       │ :9740 (limited password)
                                                ┌──────▼───────┐
                                                │   phoenixd   │ ──► Lightning (mainnet)
                                                └──────────────┘
```

| Port | Exposed? | What |
|---|---|---|
| 80, 443 (tcp+udp) | public | Caddy: landing page at `/`, mint API at `/v1/`, buyer checkout at `/checkout/`, operator GUI at `/operator/`, `GET /control/status` |
| 3335 (`HASHU_STRATUM_PORT`) | public | Stratum, plain or TLS (`stratum+ssl`) on the same port: the `relay` container (host 3335 → relay 3333 → hashu 3333) |
| 8085 | compose network only | Cashu mint API (behind Caddy) |
| 3334 | compose network only | control API + operator GUI (behind Caddy) |
| 9740 | compose network only | phoenixd HTTP API |
| `mdk:3030` | behind Caddy at `https://$HASHU_MDK_DOMAIN/` | optional MDK dashboard demo (`COMPOSE_PROFILES=mdk`; `/mdk` on the mint redirects there) |
| `caddy:8080` | compose network only | the same site over plain HTTP for the optional `tor` service, which serves it at `http://<key>.onion` ([Tor](#tor-onion-address)) |

phoenixd never gets a host port. Hashu talks to it with phoenixd's
**limited-access** password, which can create invoices and read payments
but cannot send, so even a compromised mint cannot spend the wallet.

## Quick start

On a fresh Ubuntu or Debian server (2 GB RAM is enough) whose ports 22,
80, 443 and 3335 are open, with an A record for your mine's domain
pointing at it:

```bash
curl -fsSL https://raw.githubusercontent.com/asherp/hashu/main/deploy/install.sh | sudo bash -s -- --auto-update
```

[`install.sh`](install.sh) installs Docker if needed, clones the code to
`/opt/hashu`, asks for the two settings only you can choose (the mine's
domain and the pool your rigs mine to when idle), generates the phoenixd,
database and operator passwords into `deploy/.env` (mode 600), pulls the
published images and starts the stack. It prints the operator password
once: store it. Then back up the two seeds (step 4 below). An existing
`.env` is kept, so running it again only updates and restarts.

Without a terminal (cloud-init, scripts) it takes the answers from the
environment and stops naming any that is missing: `HASHU_DOMAIN`,
`HASHU_UPSTREAM`, optionally `OPERATOR_PASSWORD`, `HASHU_MINT_NAME`,
`HASHU_MINT_CONTACT`. [`cloud-init.yaml`](cloud-init.yaml) is a template
to paste as a new server's user data, so it comes up running.

Everything optional (payment rails, pricing, your rigs' secret,
suppliers, terms) is a line in `deploy/.env`, listed below; after an
edit, `docker compose up -d` applies it.

### Updates

[`deploy.sh`](deploy.sh) deploys new images safely:

```bash
/opt/hashu/deploy/deploy.sh --git      # --dry-run shows what would change
```

It pulls the code and images and restarts only the services whose image or
compose definition changed. When the mint image changed, it stops `hashu`
and archives its data volume (mint seed, cdk database, redemption journal)
to `deploy/backups/` before the new version can migrate the database,
keeping the newest 10.

Deploys restart the mint over open orders. Redemptions can last days, so
the timer and the GitHub workflow run `deploy.sh --force`: each open
redemption resumes from the ledger (`redemptions.jsonl`) while the relay
holds its rigs and resumes them within 5 to 15 seconds, so an order loses
only those seconds of delivery. `deploy.sh` logs how many it restarted
over, and once the new mint answers it checks that the mint reports the
same number open, failing loudly if not. Run by hand without `--force`, it
waits for open redemptions to finish instead (`--wait`, default an hour,
then exits 75 and changes nothing).

`install.sh --auto-update` runs `deploy.sh --git --force` every 15 minutes
from a systemd timer (`systemctl list-timers hashu-deploy.timer`, logs in
`journalctl -u hashu-deploy`). Running `install.sh` on a server that
already has a `.env` updates the running mine through `deploy.sh --force`
too, so it never restarts the mint without a backup. The timer's command
is written only by `install.sh`: after upgrading from a version whose
timer waited for redemptions, run `install.sh --auto-update` once more.

#### Deploy from GitHub

To have each release land as soon as its images are published (every
push to main, and the `wallet_only` runs a wallet merge starts), let
[`.github/workflows/deploy.yml`](../.github/workflows/deploy.yml) run
`deploy.sh --git --force` over SSH. Keep the timer too, as a fallback for
a missed run.

1. On the server, make a key for GitHub that may only run
   [`ssh-deploy.sh`](ssh-deploy.sh), a forced command that accepts
   `deploy.sh`'s options and nothing else (use your checkout's path):

   ```bash
   ssh-keygen -t ed25519 -N '' -C github-deploy -f /root/github-deploy
   echo "restrict,command=\"/opt/hashu/deploy/ssh-deploy.sh\" $(cat /root/github-deploy.pub)" >> /root/.ssh/authorized_keys
   cat /root/github-deploy            # -> DEPLOY_SSH_KEY, then: shred -u /root/github-deploy
   ssh-keyscan -t ed25519 localhost | sed "s/^localhost/<your server address>/"   # -> DEPLOY_KNOWN_HOSTS
   ```

2. In your repository, Settings > Secrets and variables > Actions, add
   `DEPLOY_HOST` (the server's address), `DEPLOY_SSH_KEY`,
   `DEPLOY_KNOWN_HOSTS`, and `DEPLOY_DIR` if the checkout isn't
   `/opt/hashu` (`DEPLOY_USER` if not root).
3. Actions > deploy > Run workflow. The log shows what changed, or
   "already up to date".

To pin a build, set `HASHU_IMAGE_TAG=sha-<commit>` in `.env`. To restore a
backup: `docker compose stop hashu`, then
`docker run --rm -v hashu_hashu_data:/data -v /opt/hashu/deploy/backups:/b alpine:3 sh -c 'find /data -mindepth 1 -delete && tar xzf /b/<archive> -C /data'`,
then `docker compose up -d hashu`.

The sections from "Configuration" on cover the same steps by hand.

## Configuration

Copy [`.env.example`](.env.example) to `.env`. Five variables are
**required** and have no defaults; `docker compose up` refuses to start
and names the first one missing (`required variable HASHU_UPSTREAM is
missing a value: set HASHU_UPSTREAM in .env ...`). The images check them
again at startup, so running them without compose fails the same way.

| Variable | Required | What |
|---|---|---|
| `HASHU_DOMAIN` | **yes** | Public host name of the mint (`mint.example.com`), an A record pointing at this machine. Caddy's certificate, the mint URL in every token (`HASHU_MINT_URL=https://$HASHU_DOMAIN`). |
| `HASHU_UPSTREAM` | **yes** | Fallback idle pool (`stratum+ssl://host:port` where the pool offers TLS, e.g. `stratum+ssl://stratum.braiins.com:3443`; `stratum+tcp://host:port` or `stratum2+tcp://…` also work): where a rig mines when no redemption needs it and it named no `pool=` and isn't a mainnet address. The miner's username passes through, so it must be valid there, unless `HASHU_UPSTREAM_ACCOUNT` is set. Changing it doesn't change which rigs are yours. The operator app (Prices > Default pool) can change it at runtime; a saved choice wins over this. |
| `HASHU_UPSTREAM_ACCOUNT` | no | Pool account your rigs mine under on `HASHU_UPSTREAM`: a rig `old.bitaxe` authorizes there as `<account>.bitaxe`, so switching accounts needs no change on the rigs. Applies to your rigs only (`pw=` secret, or the deprecated prefix); supplier and other miners keep their names. Unset: each rig's own user. Changeable in the operator app. |
| `PHOENIXD_PASSWORD` | **yes** | phoenixd full-access password (stays inside phoenixd). `openssl rand -hex 32` |
| `PHOENIXD_LIMITED_PASSWORD` | **yes** | phoenixd limited password given to hashu (invoices only, cannot send). |
| `OPERATOR_PASSWORD_HASH` | **yes** | bcrypt hash for the operator login at `/operator/` (`caddy hash-password`). The mint checks it: five wrong passwords per address lock that address out for 15 minutes, sessions last 12 hours, and cross-site POSTs are refused. |
| `OPS_DB_PASSWORD` | **yes** | Password of the `ops-db` Postgres service (compose network only, volume `ops_data`) that keeps the operator dashboard's live feed across restarts: hashrate chart, per-rig work, proxy counters, redemption times. `openssl rand -hex 32` (hex: it goes in a URL). |
| `OPERATOR_USER` | no | Operator GUI user, default `operator`. |
| `HASHU_MINE_ALIASES` | no | Other host names of this mine, space separated (e.g. `mint.example.com` next to `HASHU_DOMAIN=mine.example.com`). Each serves the same mine with the same keysets exactly like `HASHU_DOMAIN` (never redirected: tokens, wallets and payment requests may name it), is listed after `https://$HASHU_DOMAIN` (the primary) in `/v1/info` `urls` and in the mine's signed Nostr listing (`u` tags, primary first), so Hashu.me folds a mine saved under an alias into the primary, and answers for `<name>.<alias>` supplier hosts. Needs A records (and a wildcard for suppliers) pointing here. See [Moving the mine to a new name](#moving-the-mine-to-a-new-name). Default none. |
| `HASHU_EXTRA_DOMAINS` | no | More host names for the same site, with the splash page (`site/`) at `/`. The first one is the splash page's link preview URL (`og:url`, `og:image`). Default none. |
| `HASHU_MINT_NAME`, `HASHU_MINT_DESCRIPTION` | no | NUT-06 name and description (defaults: `Hashu` and a generic description). |
| `HASHU_MINT_ICON_URL` | no | NUT-06 logo wallets show beside the mint (default: Hashu's mark at `<mint url>/nostr/avatar.png`; empty: none). |
| `HASHU_MINT_CONTACT` | no | Operator contact, `method:info` pairs, comma separated (`email:ops@example.com,nostr:npub1...`). Shown in wallets and on the landing page; default none. |
| `HASHU_OPERATOR_SECRET_SHA256` | no | SHA-256 hex of your rigs' secret (`printf %s "$SECRET" \| sha256sum`). Rigs with `pw=$SECRET` in their password are yours whatever their user: only they fill this mint's orders, other miners stay where they idle. The operator app's Rig secret card (`/api/rig-secret`) can generate or set one; that saved hash wins over this one, and Clear goes back to it. When it changes, rigs on the old secret stay the mine's until they reconnect (or drop the old one at once). Unset: any connected rig may be borrowed. |
| `HASHU_OPERATOR_WORKER` | no | **Deprecated**: pool-user prefix (`<user>.<rig>`) of your rigs, used by the operator app's Add worker. It no longer marks rigs as yours: anyone can pick a name. Give every rig, rented ones too, `pw=<secret>` and set `HASHU_OPERATOR_SECRET_SHA256`. Set without it, no rig fills this mint's orders. |
| `HASHU_SUPPLIERS_FILE` | no | Registered suppliers (JSON in the data volume, e.g. `/data/suppliers.json`; see [docs/mine/bitaxe.md](../docs/mine/bitaxe.md)). Each gets its own mint at `<name>.$HASHU_SUPPLIER_DOMAIN` (or `<name>.$HASHU_DOMAIN` when that is unset); add a wildcard A record for it. Unset: none. |
| `HASHU_SUPPLIER_DOMAIN` | no | Domain supplier mints are named under, e.g. `example.com` for `alice.example.com` (hashu.io uses `hashu.io`). Needs a wildcard A record `*.$HASHU_SUPPLIER_DOMAIN`; certificates are issued per registered name on demand. Sign-up refuses reserved names (`app`, `www`, `mint`, `api`, `pool`, `wallet`, ...). `<name>.$HASHU_DOMAIN` keeps answering for mints made before. Unset: `<name>.$HASHU_DOMAIN`. |
| `HASHU_ENCRYPTED_POOLS_ONLY` | no | `true`: redeem only to pools the proxy reaches encrypted, `stratum+ssl://` (TLS, certificate checked) or `stratum2+tcp://` (Stratum V2). Quotes and pool changes naming a plain `stratum+tcp://` main or backup pool are refused. Default `false`: plain pools are accepted, and the wallet's pool check warns about them. Plain Stratum V1 can be hijacked in transit ([Braiins, 2026-11-25](https://braiins.com/blog/bitcoin-hashrate-hijacking-unencrypted-stratum-v1)). |
| `HASHU_REDEEM_POOLS` | no | Pools redemptions may go to, comma-separated: `known` (the pools in the [redeem guides](../docs/redeem/)), `host` (any port) or `host:port`. Quotes, pool changes, redeem requests and pool checks naming another main or backup pool are refused, so redeemers can't point the rigs back into a Hashu mine. The compose file sets `known`; set it empty for any pool (the binary's default). Open redemptions keep their pool. |
| `HASHU_ALLOW_PRIVATE_POOLS` | no | `true` lets redeemers' pools (and the wallet's pool check) be on private addresses: loopback, LAN, container networks. Only for local testing. Default `false`: the proxy resolves a redeemer's pool once and dials it only if every address is public, so a buyer can't point the mine into its own network. Pools the operator sets (`HASHU_UPSTREAM`, home pools) may be anywhere. |
| `HASHU_HOME_SOLO_UPSTREAM`, `HASHU_HOME_POOLS`, `HASHU_HOME_POOLS_OFF` | no | Home pools for Bitaxes ([docs/mine/bitaxe.md](../docs/mine/bitaxe.md)): default solo pool `solo.ckpool.org:3333`, allowed `pool=` hosts (public pools), or `true` to turn home pools off. |
| `HASHU_WAITLIST` | no | `true` serves the hosted-mint waitlist for miners at `/waitlist/` (email, Nostr npub or other contact, plus optional mint name, hashrate in TH/s, PH/s or EH/s, commitment horizon, payout preferences (any of several) and note; no IPs stored; rate limited). Sign-ups go to `waitlist.jsonl` in the data volume and are listed, exported as CSV and deleted at `/operator/waitlist`. Default `false`. |
| `HASHU_NOSTR_RELAYS` | no | Nostr relays each hourly reliability record is posted to (comma separated). Default: damus, nos.lol, primal. Empty: records are only served by the mint. |
| `HASHU_TIPS` | no | Tips on the mint's Nostr profile, to support Hashu's development (a tip buys no vouchers). `on` (default): the mint's own `tips@<mint host>` with NIP-57 zap receipts, via phoenixd. A Lightning address or LNURL: point the profile there. `off`: none. Supplier mints use their own `lnurl`. |
| `HASHU_NOSTR_ABOUT` | no | The `about` of the main mint's Nostr profile, exactly as written. Default: "Hashu mints hash vouchers redeemable for hashrate directed at your pool." Supplier mints keep their own. |
| `HASHU_OTS_CALENDARS` | no | OpenTimestamps calendars that timestamp each hour (comma separated). Default: the two opentimestamps.org pools and eternitywall. Empty: no timestamps. |
| `HASHU_EPOCHS`, `HASHU_EPOCH_ESPLORA` | no | `true` dates vouchers to Bitcoin difficulty epochs (#126): one TiH keyset per 2,016-block epoch, live sales only for the current epoch (the stock covers what is left of it), and melt method `epoch` converts expired vouchers to the current epoch or the next one with room. State in `epochs.json` in the data volume; see `/v1/hashu/epochs`. Vouchers sold before it was turned on stay perpetual. The chain tip comes from `HASHU_EPOCH_ESPLORA` (default Blockstream mainnet). Default `false`. |
| `HASHU_EXPIRED_POOL_MINT`, `HASHU_EXPIRED_POOL_STRATUM`, `HASHU_EXPIRED_POOL_WORKER` | no | Designated pool for expired epochs (#228), with `HASHU_EPOCHS=true`: the pool's mint (a Hashpool mint) and its Stratum endpoint, both or neither. When an epoch ends its keyset is sealed (no swaps, conversions or hashrate redemptions), the mine opens its own redemption for the epoch's unspent TiH into that pool as `<key>.<worker>` (key derived from the mint seed; worker default `hashu`), ramps under three times the rate the pool has seen it hold, and keeps the ehash the pool pays per epoch in `expired-ehash.json` (back it up with the seed). Holders claim a pro-rata share with melt method `expired` and fetch it at `/v1/hashu/epochs/claim/{quote}`. Epochs that ended before the pool was set keep 1:1 conversion. Unset: expired vouchers convert 1:1. Only the starting value: the operator can turn the pool on or off and change it in the operator dashboard (Prices > Expired epochs, `POST /api/expired-pool`), saved in `operator-settings.json`, which wins over these from then on. Turning it off seals no new epoch; sealed ones stay sealed and claimable. The dashboard also takes up to 3 backup ehash pools the mine's redemption fails over to (own key at each). |
| `HASHU_STRATUM_PORT` | no | Host port for miners, default `3335`. |
| `HASHU_STRATUM_TLS_DOMAIN` | no | Whose certificate the Stratum port serves to miners that connect over TLS (`stratum+ssl://<this name>:$HASHU_STRATUM_PORT`). The relay reads it from Caddy's data volume and reloads it when Caddy renews it; until Caddy has one, TLS handshakes fail and plain Stratum works. Default `$HASHU_DOMAIN`; set it to one of `HASHU_MINE_ALIASES` if miners use that name. |
| `HASHU_RELAY_HOLD_SECS` | no | How long the Stratum relay holds a miner while `hashu` is down (deploy, crash) before closing its connection, default `300`. |
| `HASHU_STRATUM_URL` | no | The Stratum address miners are told to use. Kept between the mine and its suppliers: the operator dashboard's Stratum tile, the supplier sign-up response and a supplier's dashboard (with its key). Public pages and `/checkout/api/info` never show it. Default `stratum+tcp://$HASHU_DOMAIN:$HASHU_STRATUM_PORT`; set it if miners reach the proxy under another host or port (a load balancer, a different DNS name), or to `stratum+ssl://$HASHU_DOMAIN:$HASHU_STRATUM_PORT` to tell miners to connect over TLS (the same port serves both). |
| `HASHU_PRICE`, `HASHU_MSAT_PER_PIH`, `HASHU_NETWORK` | no | Pricing: `mrr` (default), `esplora` or `fixed`; fallback 12,500 msat per PiH (≈ 40 sats per TH-hour). |
| `HASHU_LIGHTNING`, `PHOENIXD_CHAIN` | no | `phoenixd` (default), `fake`, `off`; `mainnet`. |
| `HASHU_USDT_DEPOSIT`, `HASHU_USDC_DEPOSIT` + `HASHU_USDT_PER_PIH` or `HASHU_USD_PER_BTC` | no | Stablecoin rails, each on when its deposit address is set. Token, RPC, chain id and confirmations default to the canonical USDT (Ethereum) and USDC (Base) contracts and public RPCs. |
| `HASHU_ONCHAIN_XPUB` | no | On-chain bitcoin rail, on when set: the operator's account xpub (zpub/xpub, vpub/tpub for Testnet4, or a single-key descriptor). Each order gets a fresh address from it; the mint holds no key and never pays out. `HASHU_ONCHAIN_ADDRESS_TYPE` (plain xpub/tpub: `p2wpkh` default, `p2tr`, `p2sh-p2wpkh`, `p2pkh`), `HASHU_ONCHAIN_NETWORK` (test keys: `testnet4` default), `HASHU_ONCHAIN_ESPLORA` (default: public API for the network), `HASHU_ONCHAIN_CONFIRMATIONS` (1), `HASHU_ONCHAIN_MIN_SATS` (10000), `HASHU_ONCHAIN_MAX_OPEN` (20 unpaid orders at once; addresses are never reused, so if abandoned orders leave 20+ unused in a row the mine warns you to raise your wallet's gap limit), `HASHU_ONCHAIN_EPOCH_BRANCHES` (`false`; `true` derives `<xpub>/N/i` for orders opened in difficulty epoch N, so each branch's birthday is height N×2016, but the wallet must import `wpkh(<xpub>/N/*)` per epoch to see the coins). Payments are found by a BIP-157/158 light client (`HASHU_ONCHAIN_BACKEND=cbf`, default) that matches compact filters locally, at 1+ confirmations, never the mempool; `HASHU_ONCHAIN_PEERS` pins peers (`ip:port`, e.g. your own Core with `peerblockfilters=1`), `HASHU_ONCHAIN_PROXY` a SOCKS5/Tor proxy, `HASHU_ONCHAIN_CHECKPOINT` (`height:hash`) the first-run start (default: the start of the current difficulty epoch, since no order predates it; only that block's hash is asked from Esplora). `esplora` looks up each address on the Esplora server instead. Suppliers set their own xpub at sign-up or on their dashboard. |
| `MRR_API_KEY`, `MRR_API_SECRET`, `HASHU_MRR_RENTAL_IDS` | no | Capacity from your MiningRigRentals rentals (or set them in the operator GUI). |
| `NICEHASH_API_KEY`, `NICEHASH_API_SECRET`, `NICEHASH_ORG_ID` | no | NiceHash API key for buying hashrate (all three or none; or set them in the operator GUI or app, which shows the BTC balance). The GUI's choice is saved in `nicehash.json` and wins over these. |
| `HASHU_HEAT_J_PER_TH` | no | Heat estimate default, 30 J/TH. |
| `COMPOSE_PROFILES=tor` | no | Also serve the mine as a Tor onion service, see [Tor](#tor-onion-address). Combine profiles with commas: `COMPOSE_PROFILES=tor,mdk`. |
| `COMPOSE_PROFILES=mdk` + `HASHU_MDK_DOMAIN`, `MDK_DEMO_USER`, `MDK_DEMO_PASSWORD` | no | The mock MDK dashboard demo. Off by default; when on, all three are required. |
| `HASHU_APP_DOMAIN` | no | Serves the [hashu.me wallet](https://github.com/asherp/hashu.me) (built into the caddy image) on this host, e.g. `app.hashu.io`. Needs an A record pointing here. The mint's landing and checkout pages then link to it ("Open wallet", "Open in wallet" for tokens). Unset: no wallet. |
| `HASHU_DEV_APP_DOMAIN` | no | Serves a second copy of the wallet, built from hashu.me's `dev` branch, on this host, e.g. `dev.hashu.io`, so wallet changes can be tried before a release. Needs an A record pointing here. It talks to the same mines as the released wallet (real vouchers and sats) and keeps its own browser storage, so give it its own seed. Rebuilt on every hashu.me `dev` merge. Unset: not served. |
| `HASHU_SELLER_NAME` | no | Legal name of the seller of this mint's vouchers, e.g. `Example Mining, LLC`, named on the checkout page. Unset: no seller line. |
| `HASHU_TERMS_URL` | no | The seller's terms of sale. With `HASHU_SELLER_NAME`, the checkout links them and buyers and redeemers must tick a box accepting them. Separate from the wallet's terms. |
| `HASHU_TERMS_FILE` | no | The seller's terms as Markdown, served at `/terms/` and linked from the checkout instead of `HASHU_TERMS_URL`. `deploy/terms/` is mounted at `/etc/hashu/terms`; Hashu's own terms are `/etc/hashu/terms/service-terms.md`. Startup fails if the file is missing. |
| `HASHU_SELLER_ENTITY`, `HASHU_TERMS_GOVERNING_LAW`, `HASHU_TERMS_ARBITRATION_RULES`, `HASHU_TERMS_ARBITRATION_VENUE`, `HASHU_TERMS_CONTACT` | with a terms file that uses them | Fill the terms file's `{{SELLER_ENTITY}}`, `{{GOVERNING_LAW}}`, `{{ARBITRATION_RULES}}`, `{{ARBITRATION_VENUE}}` and `{{CONTACT}}` placeholders (`{{SELLER_NAME}}` comes from `HASHU_SELLER_NAME`). Hashu's `service-terms.md` uses all six. Startup fails if the file uses one that is empty. These, and `HASHU_SELLER_NAME`, are starting values: the operator can change them in the dashboard or operator app (Seller and terms), and a value saved there wins. See `deploy/terms/README.md`. |
| `HASHU_OPERATOR_APP_DOMAIN` | no | Serves the Hashu Operator app (hashu.me built as its second app) on this host, e.g. `operator.hashu.io`. Needs an A record pointing here. Sign in with the mint URL plus the operator user and password (or a supplier mint URL and its dashboard key). Unset: no operator app; the dashboard at `/operator/` works either way. |
| `HASHU_REGISTRY`, `HASHU_IMAGE_TAG` | no | Image source for `docker compose pull` (default `ghcr.io/asherp`, `latest`). Point at your fork's registry to deploy your own builds. |

Outside Docker, `hashu mint run` reads the same `HASHU_*` variables (or
the matching flags, see `hashu mint run --help`). There `HASHU_UPSTREAM`
is required too; `HASHU_MINT_URL` may be left unset for a rehearsal on
localhost, and the daemon warns when it is unset on a public bind.

## 1. Prerequisites

- A Linux box with a public IP and Docker Engine + Compose v2
  (`curl -fsSL https://get.docker.com | sh`). 2 GB RAM is enough once
  built; the first `cargo build` inside Docker wants ~4 GB, so on a small
  VPS add swap or build the image elsewhere and `docker save | ssh … docker load`.
- A DNS name for the box: **`mint.hashu.io`** → the devbox (216.230.225.61).
  See "DNS on Squarespace" below. Until it resolves, `216-230-225-61.sslip.io`
  works as a stand-in (sslip.io maps it to that IP).
- Ports 80 and 443 free on the host for Caddy. Check first with
  `sudo ss -tlnp | grep -E ':(80|443|3335) '`; if something (e.g. a faucet
  web server) already has 80/443, either put the Hashu routes in that
  server or set Caddy's ports to others in `docker-compose.yml`.
- Firewall: allow inbound **22, 80, 443/tcp, 443/udp, 3335/tcp** (plus whatever the box already serves, e.g. ckpool on 3333).

  ```bash
  # devbox: keep ckpool (3333) and anything else it already serves open
  # BEFORE enabling ufw, or you cut off the pool. Check `sudo ufw status` first.
  sudo ufw allow 22/tcp && sudo ufw allow 3333/tcp && sudo ufw allow 80/tcp \
    && sudo ufw allow 443 && sudo ufw allow 3335/tcp && sudo ufw enable
  ```

  Note that Docker publishes ports through iptables and bypasses ufw, so
  the real protection for 8085/3334/9740 is that compose never publishes
  them. Check with `sudo ss -tlnp` after start: only 80, 443, 3335, ckpool's 3333 and 22.
  If the cloud provider has its own security group, open the same ports there.

### DNS on Squarespace

1. Squarespace → **Domains** → `hashu.io` → **DNS** (DNS Settings).
2. Under **Custom records**, **Add record**: Host `mint`, Type `A`,
   Data `216.230.225.61`, TTL default. Save. Leave the existing
   Squarespace records for the apex/`www` alone.
3. Wait until it resolves (usually minutes):

   ```bash
   dig +short mint.hashu.io      # -> 216.230.225.61
   ```

Start Caddy only after that: Let's Encrypt checks the name over port 80,
and repeated failures hit its rate limit. If Squarespace says the domain
uses external nameservers, add the same A record at that DNS provider instead.

**hashu.io and www.hashu.io (slides at https://hashu.io/slides/).** Caddy
also answers for `$HASHU_EXTRA_DOMAINS` (default `hashu.io www.hashu.io`),
serving the same site, except that `/` there is the Hashu project splash page
(`site/index.html`, baked into the caddy image) instead of the mint's landing
page. To point them here, in the same DNS settings:

- Delete the Squarespace defaults for the apex and `www` (the `@` A records
  to 198.185.159.x / 198.49.23.x and the `www` CNAME to `ext-cust.squarespace.com`).
  Squarespace may first ask you to disconnect the domain from a Squarespace site.
- Add Host `@`, Type `A`, Data `216.230.225.61`.
- Add Host `www`, Type `A`, Data `216.230.225.61` (or a CNAME to `mint.hashu.io`).

Until those resolve, Caddy simply keeps retrying their certificates and
`https://mint.hashu.io/slides/` works. To stop it trying, set
`HASHU_EXTRA_DOMAINS=` (empty) in `.env`.

The deck is built from `slides/` into the caddy image (`deploy/caddy/Dockerfile`),
together with the site and the `Caddyfile` itself,
so `docker compose up -d --build` republishes it.

## 2. Configure

```bash
git clone https://github.com/asherp/hashu && cd hashu/deploy
cp .env.example .env
openssl rand -hex 32   # -> PHOENIXD_PASSWORD
openssl rand -hex 32   # -> PHOENIXD_LIMITED_PASSWORD
openssl rand -hex 32   # -> OPS_DB_PASSWORD
docker run --rm caddy:2 caddy hash-password --plaintext 'pick-a-password'
                       # -> OPERATOR_PASSWORD_HASH (keep the single quotes)
$EDITOR .env           # HASHU_DOMAIN, HASHU_UPSTREAM, the above, optional rails
```

## 3. Start

```bash
docker compose up -d --build
docker compose logs -f
```

The first build compiles the Rust workspace and takes several minutes.
Expect `mint ready`, `control API listening`, `stratum proxy listening`,
and Caddy `certificate obtained successfully` for your domain.

phoenixd only opens its HTTP API once it has connected to ACINQ's
Lightning peer and an Electrum server (needs outbound 9735 and 50002).
Compose holds `hashu` back until phoenixd's healthcheck sees the API
answer (`docker compose ps` shows phoenixd `health: starting`, then
`healthy`). If phoenixd is still unhealthy after about four minutes,
`up -d` fails with `dependency failed to start`; check the box's
outbound firewall.

## 4. Back up the wallet seed (do this now)

If you did not set `PHOENIXD_SEED`, phoenixd created a fresh mainnet
wallet on first boot. The 12 words are the only way to recover its funds:

```bash
docker compose exec phoenixd cat /phoenix/.phoenix/seed.dat; echo
```

Write them down offline. Also keep the mint's own seed, which signs the
issued `TiH` vouchers (losing it means outstanding tokens cannot be verified):

```bash
docker compose exec hashu cat /data/seed.hex; echo
```

Both live in named volumes (`hashu_phoenixd_data`, `hashu_hashu_data`) and
survive `docker compose down` / rebuilds. `docker compose down -v` deletes
them: don't.

To move an existing phoenixd wallet (e.g. the one overpay uses) instead,
put its words in `PHOENIXD_SEED` **before the first start**. Running the
same seed in two phoenixd instances at once is unsafe; stop the other one.

### Off-droplet backups

`deploy.sh` keeps a copy of the data volume before each deploy, but on the
droplet itself. The `backup` service sends one off it every night: a dump
of the ops database (what shared mine miners are owed, their delivered
hashes, offers, the dashboard feed), the data volume (`mint.sqlite`,
the share log, journals, the mint seed), phoenixd's datadir (`seed.dat`
and its channels) and `.env`, each encrypted with your passphrase, to a
[Backblaze B2](https://www.backblaze.com/cloud-storage)
bucket. It keeps 30 days. The dashboard and the operator app show the last
one and can start one now.

1. In Backblaze: create a private bucket, then an application key limited
   to that bucket (read and write).
2. In `.env`: `HASHU_BACKUP_B2_KEY_ID`, `HASHU_BACKUP_B2_APP_KEY`,
   `HASHU_BACKUP_B2_BUCKET`, and `HASHU_BACKUP_PASSPHRASE`
   (`openssl rand -hex 32`). Keep the passphrase somewhere off the droplet
   too: without it nothing restores.
3. Start it and take a first backup now:

```bash
docker compose --profile backup up -d backup
docker compose --profile backup run --rm backup once
docker compose logs backup     # "saved 20261229T090000Z (... KB ops, ... KB data)"
```

To restore one (names are UTC times, as in the bucket):

```bash
docker compose --profile backup run --rm -v "$PWD/restore:/restore" backup restore 20261229T090000Z /restore
# restore/ops.dump: pg_restore -d hashu_ops into ops-db
# restore/data.tar.gz: untar into the hashu_data volume, with hashu stopped
# restore/phoenixd.tar.gz: seed.dat and phoenix.conf into the phoenixd_data
#   volume, with phoenixd stopped. The seed alone recovers the sats; leave the
#   old *.db out (payment history only) unless it is from just now: Lightning
#   punishes a node that runs on stale channel state.
# restore/env: deploy/.env
```

`HASHU_BACKUP_AT` (UTC, default `09:00`) and `HASHU_BACKUP_KEEP_DAYS`
(default 30) change when and how long.

## 5. First payments, fee credit and the channel

**The mint absorbs its LSP's fees.** A buyer who pays the advertised
invoice always gets the full TiH: the mint credits the invoiced amount,
never what phoenixd netted after channel fees (`hashu-mint/src/phoenixd.rs`).

A new phoenixd has no channel. What happens to incoming payments
(phoenixd 0.9.1 defaults, lightning-kmp 1.13):

- **Small payments are accepted as fee credit.** While the running total
  is below what a channel open would cost, each payment settles normally
  (the payer's wallet shows success, phoenixd marks it paid, the mint
  issues TiH) but the sats go into phoenixd's *fee credit*, not its
  balance. `getinfo`/`getbalance` show them as `feeCreditSat`; they can't
  be withdrawn, only spent on the channel open. Demo-size buys (tens to
  hundreds of sats) all land here, which is fine: the mint never pays out.
- **The channel opens once the credit (plus the next payment) can pay for
  it.** ACINQ opens a channel with `--auto-liquidity` of inbound liquidity
  (default 2,000,000 sats) and charges about 1% of that as a service fee
  (~20,000 sats) plus the on-chain mining fee, taken from the fee credit
  and the triggering payment. After that, payments settle straight into
  the balance with no fee.
- **When a payment is rejected.** Only in two cases, both tied to high
  on-chain feerates: the fee credit would pass `--max-fee-credit`
  (default 2.5% of auto-liquidity = 50,000 sats) before it covers an open,
  or the channel open's mining fee is above `--max-mining-fee` (default 1%
  of auto-liquidity = 20,000 sats). At normal
  feerates neither happens.

Knobs (set in `.env`, passed through `PHOENIXD_EXTRA_ARGS`):

```bash
# more headroom when mainnet fees spike
PHOENIXD_EXTRA_ARGS=--max-fee-credit=125k --max-mining-fee=50000
```

Don't set `--auto-liquidity=off`: it also turns the fee credit off
(it defaults to 2.5% of 0), so every payment is rejected until a
channel exists. There is no setting that opens a channel for less than
the 2m-sat minimum's ~1% service fee.

**Pre-opening the channel (optional).** If you want buyer sats to be
real, spendable balance from the first sale, or want the ~20k sat open
out of the way before the demo, make one buy yourself of about 25,000
sats (more when mempool fees are high). Then check:

```bash
docker compose exec phoenixd /phoenix/phoenix-cli \
  --http-password="$(grep ^PHOENIXD_PASSWORD= .env | cut -d= -f2)" getinfo
```

`channels` should show one `Normal` channel with inbound liquidity.
Skipping this is fine for the demo: small buys succeed as fee credit.

## 6. Smoke test

From any machine:

```bash
D=https://mint.hashu.io

curl -s $D/v1/info | jq '{name, nuts: (.nuts|keys)}'          # mint is up, TLS works
curl -s $D/v1/keysets | jq '.keysets[] | {id, unit, active}'  # unit "tih"
curl -s -X POST $D/v1/mint/quote/bolt11 -H 'content-type: application/json' \
  -d '{"amount": 1, "unit": "tih"}' | jq                      # real mainnet invoice
curl -s -o /dev/null -w '%{http_code}\n' $D/checkout/       # 200, public buyer page
curl -s $D/control/status | jq                                # redemptions (read-only)
curl -s -o /dev/null -w '%{http_code}\n' $D/operator/         # 401 without login
curl -s -o /dev/null -w '%{http_code}\n' -X POST $D/control/redemptions   # 404, stays private
nc -vz mint.hashu.io 3335                                  # Stratum reachable
```

End to end with the example wallet (from a checkout of the repo):

```bash
cargo run -p hashu --example buy_and_redeem -- \
  https://mint.hashu.io bolt11 2 stratum+tcp://stratum.braiins.com:3333 <braiins-user>.redeem
```

It prints the invoice; pay it from any Lightning wallet, then it redeems
to that mainnet pool and worker. Point a miner (Bitaxe, see [docs/mine/bitaxe.md](../docs/mine/bitaxe.md), or the Heatbit via the MDK app) at
`stratum+tcp://mint.hashu.io:3335` and watch the redemption fill in the
operator GUI at `https://mint.hashu.io/operator/`.

**Rehearsal without money:** set `HASHU_LIGHTNING=fake` and
`HASHU_PRICE=fixed` in `.env`, then `docker compose up -d hashu`. Every
invoice pays itself. Switch back before judges try it.

## 7. MDK heater app

The MDK app polls the control API to know when to move the heater onto
the proxy. Point it at the public read-only route:

```
hashuControlUrl = https://mint.hashu.io/control
```

and the miner pool at `stratum+tcp://mint.hashu.io:3335`.
`/control/status` lists open redemptions (pool URL, worker name,
progress). If that should not be public, remove the `/control/*` block
from the Caddyfile and reach 3334 over an SSH tunnel instead.

### MDK dashboard on the site

With `COMPOSE_PROFILES=mdk` in `.env`, `docker compose up -d` also starts
the MDK demo for judges to click through, with no hardware:

- **`mdk`**: the MDK stack (Kernel, heater Worker with its mock heater,
  Hashu Heater app, Gateway), two fake pools that accept every share, and
  the built MDK dashboard, served with the Gateway behind one port (3030).
- **`mdk-hashu`**: a separate demo mint + proxy (`--lightning fake`,
  `--price fixed`, `--control-allow-open`, upstream = the fake home pool).

Set `HASHU_MDK_DOMAIN` (e.g. `mdk.<ip-with-dashes>.sslip.io`, no DNS
change needed), `MDK_DEMO_USER` and `MDK_DEMO_PASSWORD` (12+ characters);
the mdk container refuses to start without the last two. Open
**https://$HASHU_DOMAIN/mdk** (redirects to `https://$HASHU_MDK_DOMAIN/`),
sign in with `MDK_DEMO_USER` / `MDK_DEMO_PASSWORD`, open
**Hashu Heater** and press **Redeem**. The heater switches to the demo
proxy, the ≈ 1 TH-hour (3,274 TiH) fills in about 90 s, and it switches back.

The dashboard needs its own host because the MDK shell serves from `/`.
The demo is isolated on purpose: the mock heater's shares are fake, so it
never mines on the live mint or a real pool, and the demo mint is only
reachable on the `mdk` network. Kernel state resets on every restart. To
use your own name, add an A record and set `HASHU_MDK_DOMAIN`.

## 8. Rented hashrate from MiningRigRentals

With no Bitaxe at hand, rent SHA-256 hashrate on MiningRigRentals (MRR)
and point it at the **Hashu proxy**, not at the pool directly. Only shares that pass
through the proxy are seen, committed and credited to redemptions; a rig
pointed straight at the pool mines fine but Hashu never knows.

The demo mines **mainnet**: MRR rigs refuse Testnet4 jobs (Testnet4's
future-stamped `ntime`), so the idle route is a mainnet pool (Braiins,
`HASHU_UPSTREAM`) and redemptions go to mainnet pools too.

```
MRR rig ──stratum+tcp://mint.hashu.io:3335──► hashu proxy ──► braiins (default, mainnet)
                                                         └──► redeemer's pool (while a redemption is open)
```

**Add the pool on MRR** (Account → Pool Profiles, or the pool list when
renting):

| Field | Value |
|---|---|
| Algorithm | SHA256 |
| Pool host | `stratum+tcp://mint.hashu.io` |
| Port | `3335` |
| Worker / username | `<braiins-user>.mrr`: on the idle route this name reaches Braiins unchanged, so it must be a Braiins account |
| Password | `x` |

Don't append NiceHash's `#xnsub` to the URL. Hold off on a backup pool
that goes straight to the pool: MRR fails over to it whenever the proxy
drops the rig (see below), and those shares bypass Hashu. If you want a
backup, add the same proxy URL again.

**How much to rent.** A TiH is 2^40 hashes, so 1 TH/s for one hour is
≈ 3,274 TiH and a rig of R TH/s fills ≈ 54.6 × R TiH per minute. A 100 TH/s
rental fills a 16,384 TiH (≈ 5 TH-hour) redemption in 3 minutes; 1 PH/s
fills it in 18 seconds. For a live demo, size the
redemption so it takes 2–5 minutes at the rented rate, so the judges see
the graph climb and the melt turn `PAID`. MRR rental hashrate takes a few
minutes to ramp up after the rental starts, so start it ~15 minutes early.

**What the proxy does with an MRR rig** (it is a pass-through Stratum V1
proxy, one upstream connection per miner connection):

- `mining.configure` (version rolling) and `mining.set_difficulty` are
  forwarded unchanged; the rig gets a small proxy-owned extranonce so it
  can be moved between pools in place. So
  difficulty is whatever the upstream pool's vardiff sets (Braiins handles
  big rigs fine). Crediting is by
  share difficulty (`difficulty × 2^32` hashes, so 256 difficulty-1 shares
  make a TiH), so a TiH is a TiH at any difficulty.
- When a redemption opens or fills, the proxy **switches the rig's pool
  in place**: the rig's connection stays up and gets the new pool's
  difficulty and a clean job, with the worker name rewritten to the
  redeemer's. The log shows `switched pool without reconnecting the
  miner` with `switch_ms`. If the new pool can't take the rig in place
  (extranonce2 under 6 bytes, version rolling not granted) the proxy
  closes the connection instead and the rig reconnects in seconds; the
  MRR rental page may then briefly show the pool as down. Set
  `HASHU_SWITCH_MODE=reconnect` to always reconnect.
- The redemption pool in the demo is Braiins too, under a different
  worker (`<braiins-user>.redeem`), so the Braiins dashboard shows the
  redeemed hashrate as its own worker.

**Confirm hashrate is arriving:**

1. MRR rental page: the rig shows the pool connected and a nonzero
   hashrate after ramp-up.
2. `docker compose logs -f hashu`: a new connection from MRR's IP, then
   metrics lines every 30 s with `shares_accepted` climbing.
3. `curl -s https://mint.hashu.io/control/status | jq .metrics`:
   `connections_accepted` ≥ 1 and `shares_accepted` rising.
4. Operator GUI at `https://mint.hashu.io/operator/`: the live hashrate
   graph tracks the rented TH/s (averaged over `--hashrate-window`,
   default 60 s). Open a redemption (e.g. `buy_and_redeem` above): the
   rig switches pools, `shares_credited` starts rising and the cumulative TiH
   graph climbs to the target, then the rig goes back to the idle route.

## 9. Demo script (mainnet)

Price check: the MRR floor is about 0.00045 BTC/PH/day, i.e. ~2 sats per
TH-hour, ≈ 625 msat per PiH. Check the live price with a 4,096 TiH (4 PiH,
≈ 1.25 TH-hour) quote:

```bash
curl -s -X POST https://mint.hashu.io/v1/mint/quote/bolt11 \
  -H 'content-type: application/json' -d '{"amount":4096,"unit":"tih"}' | jq .request
```

(decode the invoice amount in any wallet). Sizes below assume a 100 TH/s
rental; scale with ≈ 54.6 × R TiH per minute.

Before going on stage (~15 min early):

1. MRR rental running against `stratum+tcp://mint.hashu.io:3335`, user
   `<braiins-user>.mrr`. Braiins dashboard shows worker `mrr` hashing,
   operator GUI shows the live hashrate.
2. Do one tiny rehearsal buy. Before the first channel it settles as fee
   credit (section 5), which is fine.

On stage:

1. **Buy.** Open `https://mint.hashu.io/checkout/` (or run the wallet
   example) for **16,384 TiH** (≈ 5 TH-hours); pay the ~10 sat invoice
   from a phone wallet. The tokens appear.
2. **Redeem.** Melt 16,384 TiH with method `hashrate` to
   `stratum+tcp://stratum.braiins.com:3333`, worker `<braiins-user>.redeem`:

   ```bash
   cargo run -p hashu --example buy_and_redeem -- \
     https://mint.hashu.io bolt11 16384 stratum+tcp://stratum.braiins.com:3333 <braiins-user>.redeem
   ```

   (does buy + redeem in one go: it prints the invoice, waits for payment,
   then redeems).
3. **Watch it fill.** Operator GUI: the rig switches to the redemption pool, the
   cumulative TiH graph climbs to 16,384 over ~3 minutes, the melt turns
   `PAID`, and the rig goes back to the idle route. On Braiins the
   `redeem` worker appears with ~100 TH/s for those minutes.

**Tell the mint how much it can sell.** The mint can only sell TiH the
rentals will still deliver: `rented TH/s × hours left − TiH owed` (vouchers
held by users, paid-but-unminted quotes and the rest of open
redemptions). Once a capacity source is set, mint quotes beyond that are
refused on every rail, the checkout shows "N TiH available" and the
landing page shows the same number. Rental capacity is *declared*, from the
rentals MRR reports, not the hashrate the proxy measures. Your own rigs can
add live capacity too (below). The smallest purchase is 1,024 TiH
(2^10 = 1 PiH, ≈ 0.31 TH-hours), so headroom under that cannot be sold: a 1 TH/s
rental with 15 minutes left is ≈ 820 TiH of capacity and 0 available.
The checkout, landing page and operator GUI then say so ("819 TiH
headroom, below the 1,024 TiH minimum") instead of a bare 0. For a
Bitaxe-class rig (≈ 1.1 TiH/s) 1,024 TiH is about 15 minutes of hashing. Three sources:

- **Automatic, from MRR.** Put `MRR_API_KEY` / `MRR_API_SECRET` (the same
  key `btc-rent.py` uses) in `.env`. The mint reads `GET /rental?type=active`
  every minute and takes each rental's advertised hashrate and end time.
  If the account also has rentals mining somewhere else (the fx-faucet),
  list the ones on the proxy in `HASHU_MRR_RENTAL_IDS=123,456`. Or paste
  the key pair (and rental ids) into the operator GUI's *MiningRigRentals*
  card instead: the mint checks them with MRR, saves them in
  `/data/mrr.json` (mode 0600) and starts syncing, no restart. A choice
  saved there, including *Disconnect*, wins over the env on restart; delete
  `mrr.json` to go back to the env. The card lists the synced rentals and
  shows only the key's last 4 characters.
- **Live hashrate of your own rigs** (a Bitaxe at home). In the operator
  GUI's *Live hashrate* card set a horizon (at least 1 hour): the rigs
  filling this mint's orders back a stock of TiH, the same rule supplier
  mints sell by (#92). Every hour it is topped up to their average
  hashrate (EWMA, half-life = horizon / 2) × the horizon, less what the
  mint owes beyond its rentals; in between only sales take it down, so the
  quantity on sale holds still and the checkout ETA moves instead. The
  stock is kept in `capacity.json`. Only hashrate above what running
  rentals declare counts, so rented rigs are not counted twice. Rigs count
  when they serve this mint: those with `pw=<operator secret>`, pointed at
  `$HASHU_STRATUM_URL` (by default `stratum+tcp://$HASHU_DOMAIN:3335`;
  the dashboard's Stratum tile shows it), or any unregistered rig when
  neither `HASHU_OPERATOR_SECRET_SHA256` nor `HASHU_OPERATOR_WORKER` is set. Home-pool-only and
  supplier rigs do not. If the rigs go quiet the listed stock still
  stands until it sells, so delivery slows rather than the stock vanishing.
  API: `{"live_horizon_hours": 24}`, `null` turns it off,
  `{"restock_live": true}` restocks now.
  Hashrate bought on a marketplace (NiceHash, Braiins Hashpower) arrives
  as one large connection that wants a high difficulty from the start
  (NiceHash: 500,000). Give it the password
  `pw=<operator secret>,mindiff=1048576`: the proxy never hands that
  connection less than 1,048,576, tells each pool `d=1048576` and
  `mining.suggest_difficulty` so it starts there, and still credits
  shares at the pool's own difficulty.
  A rig can state its efficiency in the same password: `jth=<J/TH>` or
  `w=<watts>` (`pw=<operator secret>,jth=17.5`). It fills in the Rig efficiency /
  Energy card; a figure typed there wins.
- **By hand**, through the API only (the GUI no longer adds manual
  rentals; it lists any left over so you can remove them):

  ```sh
  # Log in once (the session cookie lasts 12 hours), then reuse it.
  curl -s -c ~/.hashu-op -d user=operator --data-urlencode "password=$OPERATOR_PASSWORD" \
    https://mint.hashu.io/operator/login -o /dev/null
  curl -s -b ~/.hashu-op -XPOST \
    https://mint.hashu.io/operator/api/capacity \
    -d '{"rentals":[{"ths":100,"hours":3,"label":"MRR 123"}]}'
  ```

  `rentals` replaces the hand-entered list (`end_ms` in unix ms works
  instead of `hours`). `{"limit": false}` stops capping, `{"limit": null}`
  goes back to automatic (capped). It is saved in `/data/capacity.json`.

The other operator settings (issuance paused, markup, heat J/TH) are saved in
`/data/operator-settings.json` whenever they change in the GUI, and reloaded
on start. A saved value wins over its flag or env var (`--markup-bps`,
`HASHU_HEAT_J_PER_TH`); delete the file to go back to the flags.

With no rentals (no MRR key, or no active MRR rental) nothing can be
sold: the mint refuses quotes and the checkout and landing page show
"Sold out" with the buy button off. Set `{"limit": false}` (Capacity
card → Off) only to sell without a cap, for example in local testing.

## Tor (onion address)

With `COMPOSE_PROFILES=tor` in `.env`, `docker compose up -d` also starts
`tor`, an onion service for the mine. Buyers and wallets can then reach
the landing page, checkout and Cashu API at `http://<key>.onion` without
showing the mine their IP address. Tor encrypts the connection end to end
and the address is the key, so it needs no certificate.

- Outbound only: no port opens on the host. tor forwards to `caddy:8080`
  on the compose network.
- `/operator/` answers 404 over Tor. Every onion visitor reaches the mine
  from the same address, so one wrong password would lock them all out.
  Sign in on the clearnet host or the operator app.
- The mine lists `http://<key>.onion` in its info (NUT-06 `urls`) after
  `https://$HASHU_DOMAIN`. Tokens still name `https://$HASHU_DOMAIN`, so
  vouchers stay the same mine whichever way a wallet reaches it.
- Find the address: `docker compose logs tor | grep onion`, or
  `curl -s https://$HASHU_DOMAIN/v1/info | jq .urls`.
- **Back up the `tor_keys` volume.** The key is the address: lose it and
  the mine gets a new .onion.
- Turning Tor off: remove the profile, then `docker compose up -d
  --remove-orphans` and `docker volume rm hashu_onion` so the mine stops
  listing the old address at its next restart.

## Moving the mine to a new name

To change `HASHU_DOMAIN` (say `mint.example.com` to `mine.example.com`)
without stranding anyone who holds vouchers from the old name:

1. Add an A record for the new name (and `*.<new name>` if suppliers
   live under it) pointing here. Keep the old records.
2. In `.env`: `HASHU_DOMAIN=mine.example.com` (the primary) and
   `HASHU_MINE_ALIASES=mint.example.com`. If `HASHU_STRATUM_URL` is set,
   change its host too (rigs on the old name keep working: same machine).
3. Deploy (`deploy/deploy.sh`, or wait for the timer).

Both names then serve the same mine with the same keys, so every voucher
works at either. There is no "old" in what the mine publishes: its info
and Nostr listing name the primary first and its aliases after, and any
number of aliases can serve at once. Cashu wallets treat a different URL
as a different mint, so a stock wallet keeps using the name it saved
(keep serving it). Hashu.me folds a mine saved under an alias into the
primary once the mine's signed Nostr listing (kind 38172, from the key its
`/v1/info` names) lists the primary first and the saved name after it, and
both hosts report the same mine key and keysets. Keep a name in
`HASHU_MINE_ALIASES` for as long as any voucher naming it may be out
there.

## Operations

```bash
docker compose ps
docker compose logs -f hashu            # mint + proxy
docker compose logs -f relay            # miners' connections (resumes across deploys)
docker compose logs -f phoenixd
docker compose restart hashu            # open redemptions resume after the restart
# deploy a new version: CI-published images (after the `images` workflow is green),
# backing up the mint first; open redemptions resume (see "Updates")
./deploy.sh --git --force
# or build from this checkout
git pull && docker compose up -d --build
```

### Wallet merges

The hashu.me wallet (and the operator app) are baked into the caddy image.
A merge to asherp/hashu.me main starts this repo's `images` workflow with
`wallet_only` (hashu.me's `deploy-app.yml`, which needs a
`HASHU_DEPLOY_TOKEN` secret there: a fine-grained token with access to
asherp/hashu only and "Actions: Read and write"). That run publishes a new
`hashu-caddy:latest` and nothing else, so the next pull on the server
recreates only caddy:

```bash
docker compose pull caddy && docker compose up -d --no-deps caddy
```

HTTPS drops for the second or two caddy takes to restart; Stratum doesn't.

A merge to hashu.me `dev` starts the same run. The image then also carries
the wallet built from `dev`, served at `HASHU_DEV_APP_DOMAIN` when that is
set (e.g. `dev.hashu.io`), while `HASHU_APP_DOMAIN` keeps serving `main`.

Caveats for the demo:

- Open redemptions are journaled in the `hashu_data` volume
  (`/data/redemptions.jsonl`, share trees in `/data/share-audit.jsonl`), so a
  restart or redeploy resumes them: miners are resumed by the relay (or
  reconnect), get routed to the redeemer's pool again and keep crediting. Shares submitted while `hashu`
  is down are lost (the relay answers them as stale), so the redemption
  just takes that much longer.
- What miners see on a deploy: nothing, usually. Miners connect to the
  `relay` container, not to `hashu`. When `docker compose up -d` replaces
  `hashu` (it saves its state on SIGTERM first), the relay keeps every
  miner's connection open, reconnects to the new build and replays each
  miner's handshake, asking for the same extranonce. The miner just gets a
  new difficulty and job. Shares sent in the few seconds `hashu` is down
  are answered as stale. The relay lets a miner go (it reconnects, as
  before) if `hashu` is down longer than `HASHU_RELAY_HOLD_SECS` (default
  300), refuses its worker, or can't give it the same extranonce. Its
  image is rebuilt only when `hashu-relay/` changes, so ordinary deploys
  don't restart it; when it does change, miners reconnect once. `docker
  compose logs relay` shows each resume ("miner resumed on the daemon
  without reconnecting"). phoenixd is likewise only recreated when its
  image actually changes; when it is, `hashu` waits for it to be healthy,
  which can take minutes (the relay holds miners meanwhile). To redeploy
  just the mint and leave everything else running:
  `docker compose pull hashu && docker compose up -d --no-deps hashu`.
- Backup pools on rigs: a rig with a backup ("fallback") pool may switch to
  it during the few seconds `hashu` is down and never come back. Bitaxe
  firmware is reported not to return to the primary (ESP-Miner issue
  #1618), and stock Antminer firmware usually stays on the backup until
  it is restarted. Leave the backup pool empty on rigs that mine through
  Hashu, or point it at this mint's Stratum address too.
- Stratum on 3335 takes plain Stratum and TLS (`stratum+ssl`). Plain
  Stratum sends a rig's `pw=` secret unencrypted, so point rigs that
  support TLS at `stratum+ssl://`.
- The mint API has no rate limiting; fine for a hackathon, not production.
- The limited-access phoenixd password was not tested end to end before
  merging (phoenixd needs a live Lightning peer). If `hashu` logs a 401
  from phoenixd, temporarily set its `PHOENIXD_PASSWORD` in
  `docker-compose.yml` to `${PHOENIXD_PASSWORD}` (full access) and tell us.
