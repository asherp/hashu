# Changelog

What changed in the mine (hashu), newest first, per release. A PR adds an
entry at the top, above any release heading: `- #<PR> <headline>`, then up
to three indented `  - <detail>` bullets. After each release (dev merged
into main), a workflow heads its entries with `## <version>`, the crate
version YEAR.MMDD.N (UTC day, Nth release that day). Earlier entries are
merge titles, versioned the same way (crates.io only has 0.1.0 of those).

- #372 Rigs state their efficiency in the password: `jth=17.5` (J/TH) or `w=3250` (watts)
  - Stripped before the pool; a figure typed on the card wins
  - Card shows the rig's figure greyed when none is typed
- #376 Price grid sets each size's price; Prices tab shows what customers pay, Rentals what it costs; base rigs are the best value the budget buys; plans count a rental as mining once rented
  - 1 min to 24 h on a log scale plus 3 h, rows from 1 PiH, rent plus own rigs at their price; a later target never costs more than a sooner one
  - Own rigs' price = running rentals' cost per hash (none: best-value rental), never under hashprice; a size sells at it if own rigs finish it within Finish within, else its cheapest rental
  - Finish within is a slider from 1 min to 24 h

## 2027.102.1

- #374 Rentals tab: rental cost by order size and finish time
  - From the live MRR listing, your rigs, limits and open redemptions
  - Full, or less leftover time mined at mainnet hashprice

## 2027.101.8

- #370 Operator sets the redemption finish target on the renting card
  - 18 minutes at least: rentals get 15 to connect

## 2027.101.7

- #368 Checkout: Continue opens the mine's wallet (app_url) to buy there
  - "Use another wallet" keeps buying on the page
- #366 Renting card updates right after a rental; Placed row counts auto / manual
  - Last check counts the new rental; rentals list reads MRR again at once
- #364 Tests: locked trades between wallets (claim with preimage, refund after lock time)
  - Across an epoch switch and inside a future epoch

## 2027.101.6

- #361 Public info no longer shows rented TH/s or when rentals end
- #360 A new redemption rents right away, not at the 3-hour check
  - Fresh MRR prices read within a minute of it opening

## 2027.101.5

- #358 Rentals: a password the mine won't count is refused; running rentals show if connected
  - Dashboard: "Use the mine's password" button
- #357 Rentals list says who placed each rental: Auto or Manual
  - Older rentals, from before the mine recorded it, show no label

## 2027.101.4

- #355 Sales tab shows hashprice, last 24 h and all time

## 2027.101.3

- #353 For sale counts what the unspent rental budget would rent
  - Only with Auto purchase on; rigs cheaper than the sale price, 15 % margin
  - Holds steady as a rental runs out; rentals made from it count as time left
  - Rentals card shows it, or what Auto purchase would add

## 2027.101.2

- #347 Automatic renting: rents the cheapest rigs that finish waiting redemptions in time
  - Replays the rig-sharing rules with candidate rigs, planned 15 % early
  - No base rigs by default: the whole budget is for redemptions
  - Simulation on a real MRR listing (cargo test rent_search / rent_days)

## 2027.101.1

- #343 Checkout asks to agree to the Terms of Service; mine serves its terms at /terms.md
- #345 Automatic renting: base rigs from half the daily budget, in doubling sizes
  - The other half covers waiting redemptions; says what budget would cover a gap
  - Reads every rig size band, so small rigs show up
  - Saving settings plans again at once

## 2026.1231.4

- #344 Operator dashboard gets the app's rigs, add worker, rig secret, default pool and sat mints
  - Overview: rig list with Add worker, rig secret, default pool
  - Prices: sats from other mints with melts and batch threshold
- #342 Switching between two sessions on one pool gives the rig new job ids
  - Hashpool repeats job ids across sessions; rigs ignored the new job and had shares rejected
  - Late shares on the old ids still go to the old session

## 2026.1231.3

- #338 Mine tells every pool it follows extranonce changes
  - Sends mining.extranonce.subscribe after authorize; Hashpool closed sessions without it
  - A change the rig can't follow ends the session instead of failing its shares

## 2026.1231.2

- #337 Operator dashboard: Rentals tab
  - MiningRigRentals (key, automatic renting) and NiceHash sections, moved off Stock
- #336 With more redemptions than rigs, new ones wait in line
  - A running redemption keeps a rig until it is filled (no more turns)
  - Waiting ones go oldest first; spare rigs still shared after 10 s
  - ETAs follow the line
- #335 Rental card lists running and finished MRR rentals
  - Includes rentals made by hand; the mine's own show their spell name
- #334 Operator summary tiles scale hashes to TiH, PiH or EiH
  - Available, Owed, Redemption remaining and Sold (per rail too)

## 2026.1231.1

- #329 ETAs replay the mine's rig-sharing rules
  - Each running redemption gets its finish time from the mine
  - Mine publishes an amount → ETA table for new ones
- #331 Redeem box reads voucher words in any language the wallet offers
  - Czech, German, Korean, Latin, Sindarin as well as English
- #330 Glossia 0.8 (voucher words unchanged)
- #326 Operator: rentals sharing a worker get spell names; chart bands show the rental
  - Stock tab button; needs the MRR key's rent permission
  - Names carry no rental id, so the default pool can't see it
- #328 The mine proposes MRR rentals; you tap Rent to confirm
  - Stock tab card: base hashrate and rigs, 3-hourly backlog check, caps in sats
  - Auto purchase switch (off by default) rents within the caps without asking
- #324 With more redemptions than rigs, they take turns
  - A lone rig moves after 1 min to the order furthest behind schedule
  - 5 min on pools that ignore our starting difficulty, or rigs that must reconnect to move
  - SV2 pools hear the rig's real hashrate (was half)

## 2026.1230.4

- #325 Operator hashrate chart: a band per connection, spans up to 30 days
  - Rentals sharing a worker show as mrr, mrr #2, mrr #3…
  - Spans 6 h / 24 h / 7 d / 30 d from the saved history
- #323 Operator dashboard: Sales has its own tab
  - "Sales on" switch and epoch stop-selling moved there
- #321 Rigs split between redemptions by size, slowest first
  - Each order's share of hashrate ∝ its size, at most 5 min to finish
  - Free rigs placed slowest first; replaces the half-done rule
  - Checkout ETA: max(start + 5 min, amount ÷ hashrate); `delivery.min_run_s`

## 2026.1230.2

- #318 Operator dashboard lists sales
  - Time, hashes, sats or USDT taken in, price, rail
  - Last 24 h take vs rentals' daily cost
  - Blank where the mine doesn't know the amount
- #319 Rigs that can't switch pools in place reconnect once, not in a loop
  - Reconnecting rig placed on its redemption's pool before subscribe
  - Relay lets such a rig reconnect instead of resuming it

## 2026.1230.1

- #315 Rig list sums connections sharing a worker
  - Rentals on one pool profile show their total hashrate
  - Each row has a sessions count
- #314 Stop selling an epoch before it ends
  - Operator setting, default 24 h; later epochs keep selling
  - Checkout shows when to redeem by
- #316 Parallel redemptions start after 10 s, not 2 min
  - Spare rig moves; the giving redemption keeps its fastest
- #313 Price hashes from rental cost + markup
  - MRR price paid plus its 3% fee, averaged by TH/s
  - No rental cost: market, then fallback price
- #312 Miners can connect over TLS (stratum+ssl)
  - Same port as plain Stratum
  - Uses Caddy's certificate, reloaded on renewal

## 2026.1229.2

- #310 Backups run in the service's own image
  - BusyBox tar has no append: first backup failed
  - phoenixd logs left out
- #308 Back up now from the dashboard
  - Backups also hold phoenixd's seed and .env

## 2026.1229.1

- #306 Dashboard shows the last backup
  - Each run recorded in ops-db: time, size, error
  - Warns when it failed or none in 36 h
- #305 Nightly encrypted backups to Backblaze B2
  - Ops database and data volume; 30 days kept
  - Opt-in `backup` service; restore command
- #304 Lightning quotes sell from miners' offers
  - Cheapest first with the mine's own stock; markup on top
  - Sales held in ops-db; owed caps each offer
- #303 Miner delivery counts kept in the ops database
  - Added every 2 s and on shutdown; queued while it is down
  - Old `miner-deliveries.jsonl` imported once
- #301 Shared mine miners offer hashes at their own ask
  - Capped at average hashrate × horizon
  - `/v1/hashu/offers/{miner}`; operator `GET /api/offers`
  - Kept in the ops database; off without one, paused while it is down
- #296 Mine counts hashes each miner delivered
  - Per redemption, kept across restarts
  - Operator API: `GET /api/miner-deliveries`
- #300 Supplier dashboard shows the operator app's icon
- #299 Operator dashboard shows the operator app's icon
  - Tab, login page and home screen shortcut

## 2026.1226.3

- #294 Earlier redemption keeps its fastest rig in its first half
  - A starving order gets a smaller rig from it

## 2026.1226.2

- #292 Dev wallet gets its own icon and the name Dev

## 2026.1226.1

- #289 Serve the wallet's dev branch at `HASHU_DEV_APP_DOMAIN` (dev.hashu.io)

## 2026.1225.1

- #287 Find a wallet's redemptions from its seed
  - `POST /v1/hashu/redemptions/restore` takes spent voucher secrets
  - Needs every input of a melt; works for past redemptions

## 2026.1224.1

- #285 Redeem only to listed pools (`HASHU_REDEEM_POOLS`)
  - `known` = the redeem guides' pools; compose sets it
  - Checked on quote, pool change, redeem request, pool check; `redeem_pools` in info
  - Terms (2026-12-24) and site copy: redeem to listed pools
- #284 Redemptions whose pool leads back to the mine
  - Rigs are Hashu's only with `pw=<rig secret>`, set in the operator app or `HASHU_OPERATOR_SECRET_SHA256`; names alone no longer count
  - A rig named as one of the mine's own redemption workers is never borrowed (no loops, no double counting)
  - Seamless switch to a pool that is another Hashu mine no longer stalls; a pool's `client.reconnect` is no longer passed to rigs

## 2026.1221.1

- #280 hashu.io: "Hashrate in your hands", wallet up front
  - Hero wallet screenshot carousel, Nut November chip, new link preview
  - Three steps; problem, uses and run-a-mine moved to /why/ and /uses/
  - Miners card: "Your mine. Your terms." (site + mine landing, from #256)

## 2026.1220.1

- #278 Default pool account set in the operator app; rigs untouched
  - Your rigs mine there as <account>.<rig>
  - Pool and account change at runtime; idle rigs move in place
  - New optional HASHU_UPSTREAM_ACCOUNT

## 2026.1218.1

- #273 Redemptions report when they opened and every pause
  - Progress JSON: `opened_ms`, `pauses`

## 2026.1217.1

- #270 README: Zeus can't receive Hashpool msat payouts
- #269 Mine reports its version and commit
- #268 README: Minibits row in wallet matrix
- #267 README: Zeus row in wallet compatibility matrix

## 2026.1215.2

- #265 Rigs on a 4-byte pool see its own extranonce again (revert narrow 1+3)

## 2026.1215.1

- #264 Don't fail over on duplicate shares; say why a redemption moved pools

## 2026.1214.4

- #263 Expired epochs pay ehash only: no 1:1 roll forward

## 2026.1214.3

- #262 Operator sets the seller and terms values (env = defaults)

## 2026.1214.2

- #261 Hashu contacts, final service terms, rig IP audit trail

## 2026.1214.1

- #260 caddy image: fetch wallet history deep enough for its calendar version

## 2026.1213.6

- #255 Mine: list the expired-epoch claim as a melt so claims are quoted

## 2026.1213.5

- #258 Ehash reserve: keep the mine solvent in hashes

## 2026.1213.4

- #252 Expired epochs: TiH the held ehash stands for, % of unclaimed covered

## 2026.1213.3

- #254 Expired epochs: roll vouchers forward 1:1 when there's no ehash for them

## 2026.1213.2

- #251 Serve a mine under aliases (HASHU_MINE_ALIASES), primary listed first

## 2026.1213.1

- #253 Expired epochs: mine until the pool's ehash covers what is owed

## 2026.1212.8

- #250 Keep the mine's Stratum address private (off checkout info and waitlist)

## 2026.1212.7

- #249 Operator dashboard: ehash held per sealed expired epoch

## 2026.1212.6

- #248 Expired epochs: set the pool and backup ehash pools at runtime

## 2026.1212.5

- #247 Operator dashboard: split into the operator app's tabs

## 2026.1212.4

- #246 Landing page: drop "stated by the operator" from the Power card

## 2026.1212.3

- #245 Landing page: show operator-stated power and efficiency

## 2026.1212.2

- #244 Mine: report efficiency from the operator's stated J/TH per rig

## 2026.1212.1

- #243 Mine: serve /llms.txt

## 2026.1211.6

- #242 Mine: put a stopped redemption's change back in its melt quote answer

## 2026.1211.5

- #241 Operator: set the NiceHash API key, secret and org ID

## 2026.1211.4

- #240 Nostr: list the mine's .onion in its profile and NIP-87 announcement

## 2026.1211.3

- #205 Proxy: mindiff= password option sets a miner difficulty floor

## 2026.1211.2

- #239 Waitlist: draft supplier terms questionnaire

## 2026.1211.1

- #238 Serve the mine over Tor (optional onion service)

## 2026.1210.5

- #236 Ehash pools: on/off toggle instead of remove, shorter text

## 2026.1210.4

- #237 Hold small sat payments and melt them in batches; buy TiH with sats

## 2026.1210.3

- #235 Operator page: ehash made fungible, not kept

## 2026.1210.2

- #234 deploy.sh: recreate changed services so a moved tag really deploys

## 2026.1210.1

- #233 Take Hashpool ehash for TiH (1:1 by work, operator-trusted pools)

## 2026.1209.4

- #232 Add a hash price endpoint: the mine's rate per epoch it sells

## 2026.1209.3

- #229 Mine expired epochs into a designated pool; holders claim the ehash (#228)

## 2026.1209.2

- #231 Take sats from mints the operator trusts

## 2026.1209.1

- #230 Finalize redemption melts on a payment event; cdk 0.18.7; clear refusal for other mines' TiH

## 2026.1207.2

- #226 Unattended deploys restart over open redemptions (--force)

## 2026.1207.1

- #225 Deploy from GitHub with a locked-down key; install.sh updates running mines safely

## 2026.1206.4

- #224 Share timing for the wallet: sent time, rig hashrate, credit-order journal

## 2026.1206.3

- #223 Keep a redeemer's typed worker label; mine host only for a bare account

## 2026.1206.2

- #222 Credit shares at the difficulty they meet; report rigs' hashrate on progress

## 2026.1206.1

- #221 Owed: count a running redemption's vouchers once

## 2026.1205.4

- #220 One-command install and guarded deploys for other operators

## 2026.1205.3

- #219 Share stream: hold one page per stream (fixes load-test memory growth)

## 2026.1205.2

- #218 Load test harness; fix the two things it broke first

## 2026.1205.1

- #217 Rotate epoch keysets on schedule, even with redemptions open

## 2026.1204.7

- #216 Upgrade cdk 0.16 -> 0.18.4

## 2026.1204.6

- #215 README: retest blindsig 1.27.0 (mint list fixed, redeems by payment request)

## 2026.1204.5

- #214 Stream shares to the wallet over a WebSocket; journal credit times and rejected shares

## 2026.1204.4

- #211 Operator: send hashes dated to a future epoch

## 2026.1204.3

- #208 Add Rigly Block Party to the checkout pool picker, with a guide

## 2026.1204.2

- #213 Average the mine's reported hashrate over 5 minutes

## 2026.1204.1

- #212 Serve a redemption's shares to the wallet that redeemed

## 2026.1203.5

- #210 Close three security gaps: private redemption pools, pool-check DNS rebinding, forwarded-for lockout

## 2026.1203.4

- #209 Security-focused tests: logins, supplier keys, double spends, pool address guard

## 2026.1203.3

- #207 Rust test coverage to 95% (CI floor 95)

## 2026.1203.2

- #206 Test on-chain light client, future-epoch purchases, manifest and tips; coverage floor 90%

## 2026.1203.1

- #202 README: add cdk-cli to the wallet compatibility matrix

## 2026.1202.4

- #203 Redeem from any Cashu wallet by paying a payment request

## 2026.1202.3

- #201 README: wallet compatibility matrix

## 2026.1202.2

- #200 Future-epoch vouchers: trade inside their epoch, plain refusal otherwise

## 2026.1202.1

- #198 public-pool redeem preset: TLS on :4333

## 2026.1201.3

- #199 Check the mine against the Cashu NUTs it declares, in CI

## 2026.1201.2

- #197 Site: lead "Who it's for" with miners

## 2026.1201.1

- #196 Operator app: stay signed in across restarts (30 days from last use)

## 2026.1130.8

- #195 CI: fail PRs that lower test coverage (and fix main's red startup test)

## 2026.1130.7

- #194 Tests: checkout, waitlist, operator send-hashes, init prompts, public mine startup

## 2026.1130.6

- #186 On-chain rail: find payments with a compact block filter light client

## 2026.1130.5

- #193 Build only the wallet image on hashu.me merges

## 2026.1130.4

- #192 Tests: the hashu binary's subcommands and mint startup with every rail

## 2026.1130.3

- #191 Tests: stratum edge cases, SV2 translator, relay give-ups, ops database

## 2026.1130.2

- #190 Tests: check the quote before minting, so a fast fake payment is not missed

## 2026.1130.1

- #188 Tests: price oracles and checkout buy flow, plus a coverage badge per crate

## 2026.1129.8

- #189 Site: link preview card (Open Graph + X summary_large_image) for the splash page and mint landing

## 2026.1129.7

- #187 Tests: operator API over HTTP and hashu mint run startup checks

## 2026.1129.6

- #184 Site: shorter hero copy, simpler buttons; rename to "Chaumian hash vouchers"

## 2026.1129.5

- #185 Accept on-chain bitcoin payments from an xpub

## 2026.1129.4

- #183 Mint finalizes ended redemptions that no wallet checks

## 2026.1129.3

- #180 Terms: operator placeholders from env, plus wording fixes

## 2026.1129.2

- #182 Operator: set a fixed price at runtime, or sell at market + markup

## 2026.1129.1

- #181 CI: run fmt, clippy and tests on PRs and main, with tests and coverage badges

## 2026.1128.5

- #179 Compare page: side-by-side with Braiins Hashpower, NiceHash, MiningRigRentals and Luxor

## 2026.1128.4

- #178 UI: call mints "mines" on the site and served pages

## 2026.1128.3

- #177 Keep the Hashrate Service and Supplier Terms in the repo and serve them at /terms/

## 2026.1128.2

- #175 Checkout: name the seller and require accepting their terms of sale

## 2026.1128.1

- #176 Operator API: say how a new rig names itself (for Add worker)

## 2026.1127.6

- #174 Operator dashboard: hashrate chart looks back only

## 2026.1127.5

- #173 Operator dashboard: supply chart + running TiH totals

## 2026.1127.4

- #172 Landing nav: drop same-page anchor links

## 2026.1127.3

- #171 Share audit: free finished redemptions' trees; drop per-connection tree

## 2026.1127.2

- #170 Align hashu.io, mint landing and slides copy with the product

## 2026.1127.1

- #169 Operator API: app sign-in with bearer tokens and CORS; serve Hashu Operator

## 2026.1125.10

- #166 Test redemption pools before paying; warn on plain Stratum; optional encrypted-only mint

## 2026.1125.9

- #167 Capacity: time-limited hashrate sells only until it ends

## 2026.1125.8

- #168 Operator dashboard: show the live horizon as set, not cut to the epoch's end

## 2026.1125.7

- #165 Router: first half first, and retry a pool that drops a session

## 2026.1125.6

- #164 Redemptions: report when a waiting order should get a rig

## 2026.1125.5

- #163 Redemptions: starving order takes a rig from a shared one; card shows rigs + rate over chart average

## 2026.1125.4

- #160 Let wallets stop, pause, resume and change pool for their redemptions; TiH per pool

## 2026.1125.3

- #162 Site: Slides link notes the bitcoin++ Seoul honorable mention

## 2026.1125.2

- #161 images: rebuild hashu and hashu-mdk only when their sources change

## 2026.1125.1

- #159 Operator DMs live (standing relay subscription + SSE); send hashes over DM

## 2026.1124.5

- #157 Checkout: amount slider, "How many hashes?", no delivery estimate on the buy step

## 2026.1124.4

- #158 Mints advertise Hashu's mark as their logo (NUT-06 icon_url)

## 2026.1124.3

- #156 Operator test mint: same amount picker as the checkout

## 2026.1124.2

- #152 Landing: live hashrate card, hashes + hashrate first, one Pay with card per rail

## 2026.1124.1

- #154 Record rig connect/disconnect times; chart from cumulative work; pause redemptions while rigs are down

## 2026.1123.7

- #150 Add /units/ page: why vouchers count TiH and how it converts

## 2026.1123.6

- #153 Hashrate chart: 30 s buckets that conserve work, no sawtooth

## 2026.1123.5

- #151 Keep miners connected across deploys (Stratum relay + shorter gap)

## 2026.1123.4

- #149 Checkout: pick PiH, TH/s/Day or sats; center the amount, less text

## 2026.1123.3

- #148 Scale mint landing and checkout hash amounts to PiH/EiH by size

## 2026.1123.2

- #147 Set the operator's Nostr profile about (HASHU_NOSTR_ABOUT)

## 2026.1123.1

- #145 Mint DMs (NIP-17): operator inbox, supplier mints route to the supplier's npub

## 2026.1122.12

- #146 Keep the operator dashboard's live feed across restarts

## 2026.1122.11

- #144 Epochs and the hashrate planner on supplier mints

## 2026.1122.10

- #143 Publish each mint's Nostr profile (kind 0, NIP-05) and take tips/zaps

## 2026.1122.9

- #142 Keep CORS on epoch routes and rewritten keyset answers

## 2026.1122.8

- #141 Hashrate planner: plan hashrate per future epoch, show planned vs delivered (#126)

## 2026.1122.7

- #138 Date vouchers to difficulty epochs (opt-in, #126)

## 2026.1122.6

- #139 Name redeemer-pool workers after the selling mint's host

## 2026.1122.5

- #137 Let supplier mints use the miner's own LNURL-pay endpoint

## 2026.1122.4

- #136 Operator hashrate chart: EWMA with a 1- or 5-minute half-life

## 2026.1122.3

- #134 Name hosted supplier mints <name>.hashu.io and reserve operator names

## 2026.1122.2

- #135 Announce every mint on Nostr with NIP-87 (#116)

## 2026.1122.1

- #133 Advertise the public Stratum address; stack per-rig hashrate on the dashboard

## 2026.1121.2

- #132 Advertise Lightning channel privacy and on-chain payout uses on the landing pages

## 2026.1121.1

- #131 Publish each mint's hourly reliability record

## 2026.1120.6

- #130 Redeem to Stratum V2 pools; split supplier rig secrets from dashboard keys

## 2026.1120.5

- #129 Operator login with rate limiting, CSRF checks, security headers, private status

## 2026.1120.4

- #127 Waitlist form: email + npub fields, multi-select payout, TH/PH/EH units

## 2026.1120.3

- #128 Landing: rename "Today" diagram to "Without Hashu"

## 2026.1120.2

- #122 Let redemptions name fallback pools the proxy fails over to

## 2026.1120.1

- #123 Link the Hashu wallet from the hashu.io splash page

## 2026.1119.3

- #124 Hide hashu.io waitlist links when the waitlist is off

## 2026.1119.2

- #125 Landing: money flow diagrams as diamond and triangle

## 2026.1119.1

- #121 Use the Hash cup logo on the site, mint pages and slides

## 2026.1118.6

- #107 Link the wallet from the landing and checkout pages

## 2026.1118.5

- #106 Base the redeem-time estimate on the rigs that fill this mint's orders

## 2026.1118.4

- #105 Quote supplier asks in whole sats per EiH

## 2026.1118.3

- #104 Serve the hashu.me wallet at HASHU_APP_DOMAIN

## 2026.1118.2

- #103 Landing page: "Where the money goes" flow diagrams

## 2026.1118.1

- #102 Proxy: pool= picks every rig's idle pool, pw= proves operator rigs

## 2026.1117.2

- #100 Add comparison page: Cashu projects, hashrate rental, cloud mining

## 2026.1117.1

- #97 Landing page: Redeem link at the top

## 2026.1116.2

- #98 docs: redemption priority via fixed Talmud deadlines, delivered through rigs

## 2026.1116.1

- #99 scripts: Mining Rig Rentals SHA-256 rig survey

## 2026.1114.1

- #96 Live stock: seed from real hashrate after restart, top up hourly

## 2026.1113.7

- #93 Sell a fixed TiH stock restocked per horizon

## 2026.1113.6

- #91 Switch vouchers to TiH and price in msat per PiH

## 2026.1113.5

- #80 Show the waitlist next to supplier sign-up again

## 2026.1113.4

- #88 Checkout: pool drop-down from the redeem guides

## 2026.1113.3

- #86 Let suppliers set their ask to the millisat

## 2026.1113.2

- #89 Set MRR credentials from the operator dashboard

## 2026.1113.1

- #87 Count the mint's own rigs' live hashrate in sales capacity

## 2026.1112.5

- #85 deploy: wait for phoenixd's API before starting hashu

## 2026.1112.4

- #82 Show the 1 THH floor and refuse stops that return nothing

## 2026.1112.3

- #84 proxy: keep pool handshake request ids within 32 bits

## 2026.1112.2

- #79 Let suppliers sign up and sell, paid straight to their Lightning address

## 2026.1112.1

- #78 Waitlist: THH for sale = hashrate x horizon

## 2026.1111.6

- #76 Hosted-mint waitlist page for miners (/join/)

## 2026.1111.5

- #77 Change the hashu.io tagline to "Sell hashes, earn sats"

## 2026.1111.4

- #74 Give each supplier their own mint at <name>.mint.hashu.io

## 2026.1111.3

- #75 Drop dead Testnet4 pool pointers and refresh README status

## 2026.1111.2

- #73 Use glossia::cashu for THH vouchers as words

## 2026.1111.1

- #70 Keep each order on its own supplier's rigs

## 2026.1110.3

- #69 Make every deployment setting an env var, with no Hashu defaults

## 2026.1110.2

- #68 Let Bitaxes mine through one endpoint with their own home pool

## 2026.1110.1

- #67 Start each new pool near the miner's measured difficulty

## 2026.1109.3

- #65 Show THH vouchers as English words with Glossia

## 2026.1109.2

- #66 Let the redeemer stop a redemption and get change back

## 2026.1109.1

- #64 Order page for checkout redemptions: watch delivery, collect change

## 2026.1108.6

- #61 Add USDC rail; mainnet stablecoins (USDT on Ethereum, USDC on Base)

## 2026.1108.5

- #62 Settle stalled redemptions and return the rest as change

## 2026.1108.4

- #63 Redeem THH over HTTP 402 with Cashu NUT-24 (X-Cashu)

## 2026.1108.3

- #60 Route rigs by order size

## 2026.1108.2

- #59 Call THH tokens Chaumian hashrate vouchers

## 2026.1108.1

- #58 Switch pools without reconnecting the miner

## 2026.1107.10

- #51 Dial stratum+ssl:// pools over TLS and refuse unroutable pool URLs at quote time

## 2026.1107.9

- #56 Disable buying when the mint has no hashrate to sell

## 2026.1107.8

- #57 Persist operator settings across mint restarts

## 2026.1107.7

- #55 deploy: bake the Caddyfile into hashu-caddy; fix the update steps

## 2026.1107.6

- #54 Serve the redemption guides on the site at /redeem/

## 2026.1107.5

- #50 docs: per-pool redemption guides

## 2026.1107.4

- #49 melt: keep the hashrate payment stream open (fixes mint stall on 1 vCPU)

## 2026.1107.3

- #48 Publish the CLI crate as `hashu`

## 2026.1107.2

- #46 Prepare workspace crates for crates.io

## 2026.1107.1

- #45 deploy: DigitalOcean runbook + publish images to GHCR

## 2026.1106.25

- #42 Show a pasted token's THH before redeeming

## 2026.1106.24

- #41 Show the delivery ETA on the redemption graph

## 2026.1106.23

- #40 Fix redeeming from a pasted token

## 2026.1106.22

- #38 Operator GUI: estimate heat produced from delivered hashrate

## 2026.1106.21

- #36 deploy: MDK dashboard demo on the mint site (/mdk)

## 2026.1106.20

- #35 Slides: "Ehash for hashrate." title slide, site colors throughout

## 2026.1106.19

- #34 Slides: open on the privacy angle

## 2026.1106.18

- #33 hashu.io splash page

## 2026.1106.17

- #31 Slides: what works today, plus a live demo slide

## 2026.1106.16

- #32 Scan a token QR to redeem

## 2026.1106.15

- #28 Worker password, operator grid, scannable token QR

## 2026.1106.14

- #29 Serve the slide deck at /slides and answer for hashu.io

## 2026.1106.13

- #30 Landing page: prominent repo link, and /slides/

## 2026.1106.12

- #27 Mint absorbs LSP fees; document phoenixd fee credit

## 2026.1106.11

- #26 Operator test mint + redeem, checkout delivery estimate, graph and USDT fixes

## 2026.1106.10

- #25 Landing page: contact for inquiries

## 2026.1106.9

- #22 Cap THH sales at rented hashrate capacity

## 2026.1106.8

- #20 Persist redemptions across mint restarts

## 2026.1106.7

- #23 proxy: hold pool work until the authorize result

## 2026.1106.6

- #24 Deploy: run the live demo on mainnet (Braiins idle route) + demo script

## 2026.1106.5

- #21 proxy: re-send the job after authorize so MRR relays don't drop

## 2026.1106.4

- #17 Runbook: drive the demo with rented MiningRigRentals hashrate

## 2026.1106.3

- #19 Landing page at mint.hashu.io/

## 2026.1106.2

- #18 Mint: refresh stored /v1/info on every start (fixes stale mint URL)

## 2026.1106.1

- #16 Mint operator GUI and buyer checkout page

## 2026.1105.12

- #15 Deploy: docker-compose for the live demo (hashu + phoenixd + Caddy)

## 2026.1105.11

- #14 Share audit API: per-redemption trees with inclusion proofs

## 2026.1105.10

- #13 hashu mint run: launch the Hashu mint (mint + Lightning/Tether + proxy + control API)

## 2026.1105.9

- #11 Mainnet Lightning via phoenixd: pay real sats for THH, settled instantly

## 2026.1105.8

- #12 Build the Hashu heater on Tether MDK: switch pools on redeem

## 2026.1105.7

- #5 Add Testnet4 support and a rental-market hashprice oracle

## 2026.1105.6

- #9 Redirect miner hashrate to the redeemer's pool during a redemption

## 2026.1105.5

- #7 Credit accepted proxy shares to the redemption ledger

## 2026.1105.4

- #8 Tether (USDT) payment rail: buy THH with dollars

## 2026.1105.3

- #6 Lightning rail: buy THH with bolt11, priced from hashprice

## 2026.1105.2

- #4 docs: drop Lightning melt (§5.3)

## 2026.1105.1

- #2 mint: hashrate melt method via cdk custom payment backend
