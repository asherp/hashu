# Redeem to Rigly's Block Party

[Rigly's Block Party](https://blockparty.rigly.io/) is solo mining done
together: everyone mines on [solo.ckpool.org](ckpool-solo.md) under
Rigly's address, and if the party finds a block, Rigly shares the reward
by each miner's contribution and pays it to their own BTC address after
the party. Rigly runs a party every Saturday (9 am to 5 pm US Eastern, per
its [blog](https://blog.rigly.io/rigly-news-block-party-50/)).

| Field | Value |
|---|---|
| Pool URL | `stratum+tcp://solo.ckpool.org:3333` |
| Worker name | `3Gk1GfP3bHA6M2ZzK5mHdqbWN1iNsqAenH.<your BTC payout address>` |
| Worker password | anything (`x`); ckpool ignores it |

The part before the dot is Rigly's address, the same for everyone. Rigly
says it rarely changes; check the site if a redemption isn't counted. The
part after the dot is **your** payout address and nothing else: don't add
a `.label`, and don't put "rigly" in it (Rigly treats workers named that
way as its own, not bring-your-own miners). The Hashu wallet and the
checkout page fill in Rigly's part for you.

Source: blockparty.rigly.io's own page code, checked 3 Dec 2026. The
`stratum+tcp://` scheme is **(unverified)**: Rigly gives only the host and
port.

## Check it arrived

The site lists every party worker with its hashrate, its percent of the
party, and its share of the block reward. The same list is at
`https://blockparty.rigly.io/api/auctions/get-ck-workers`, which the
wallet's Rigly Block Party card reads. Your worker also shows on
`https://solo.ckpool.org/users/3Gk1GfP3bHA6M2ZzK5mHdqbWN1iNsqAenH`.

## What you're buying

A bigger slice of a lottery ticket. If the party finds a block, your part
of the reward follows your part of the party's hashrate; if it doesn't,
you get nothing back. Whether work done outside the Saturday party counts
is up to Rigly **(unverified)**, so redeem during a party to be safe.
