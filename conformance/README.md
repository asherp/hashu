# NUT conformance

Checks a running Hashu mine against the Cashu spec ([cashubtc/nuts](https://github.com/cashubtc/nuts)) with an independent client: plain HTTP, plus [cashu-ts](https://github.com/cashubtc/cashu-ts) for blinding, DLEQ, keyset ids and P2PK signatures. The mine itself runs on cdk, so these checks come from a second implementation.

The mine's own info (NUT-06) decides what is checked. A NUT or payment method it doesn't declare is **skipped** with the reason, not failed: a mint may leave optional parts out, and wallets read the same info to decide what to offer. Hashu declares no bolt11 melt because it never pays out sats. The checks only confirm that a wallet asking for one anyway gets a clean NUT-00 refusal and nothing is reserved.

Known deviations that come from cdk rather than Hashu are written as `todo` tests. They run and are reported, but don't fail the job.

## Run

```bash
cargo build -p hashu --bin hashu
cd conformance && npm ci && cd ..
conformance/run.sh target/debug/hashu
```

`run.sh` starts the mine the way the live one runs: epochs on (a stand-in chain tip, `chain-tip.mjs`), fixed price and fake Lightning, which pays its own invoices. It adds a rental so there is stock to sell, then runs `npm test`. To check another mine, run `MINT_URL=https://… npm test` in this folder. The paid checks need a mine whose invoices pay themselves.

Results go to stdout and to `conformance.xml` (JUnit). CI runs this as the `NUT conformance` job and writes a table to the job summary.

## Covered

| NUT | Checks |
|---|---|
| 00 | Errors are `{detail, code}` |
| 01 | Active keys, one point per power-of-two amount |
| 02 | Every keyset id (v1 and v2) re-derives from its keys, including Hashu's future-epoch keysets |
| 03 | Swap; refuses spent, unbalanced, forged and duplicate inputs |
| 04 | bolt11 quote fields, declared limits, unknown unit, issue once, overpay refused, descriptions |
| 05 | bolt11 melt refused when not declared; each declared method has a quote endpoint |
| 06 | Info field types; every method's unit has keys |
| 07 | Unspent, then spent |
| 08 | Skipped unless bolt11 melt is declared |
| 09 | Restore returns earlier signatures |
| 10/11 | P2PK lock needs the key's signature |
| 12 | DLEQ on mint and swap |
| 14 | HTLC lock needs the preimage; locked trade: buyer claims with key + preimage, seller refunds only after the lock time, claim vs refund signs once |
| 17 | Skipped unless subscriptions are declared |
| 20 | Locked mint quote needs its signature |
