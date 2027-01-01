//! Sales list for the operator: each paid TiH mint quote, newest first,
//! with what the buyer paid.
//!
//! Everything comes from the mint's own quotes, so the list goes back as
//! far as the mint database does (the same record "TiH sold" counts). The
//! price paid is read from what the buyer was asked to pay: the bolt11
//! invoice amount, or the on-chain/stablecoin quote's `amount_sats` /
//! `amount_micro`. Where that isn't known (an ehash swap, which pays in
//! work, or a request we can't read) the money fields are `null`, never
//! guessed. Operator test mints aren't sales and are left out.

use std::str::FromStr;

use cdk::mint::MintQuote;
use serde::Serialize;
use serde_json::Value;

use hashu_mint::payment::tih_unit;

/// Payment id prefix of an operator test mint.
const TEST_PREFIX: &str = "operator-test-";

/// One sale.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Sale {
    /// When it was paid (first payment), unix seconds.
    pub time_s: u64,
    pub quote: String,
    /// How it was paid: `bolt11`, `btc`, `usdt`, `usdc`, `ehash`, or
    /// `sats` (ecash from another mint held for a batch melt).
    pub rail: String,
    /// TiH paid for.
    pub tih: u64,
    /// Bitcoin taken in, msat; `None` when not paid in bitcoin or unknown.
    pub msat: Option<u64>,
    /// Stablecoin taken in, micro units, and its symbol.
    pub usd_micro: Option<u64>,
    pub coin: Option<String>,
    /// Future epoch it was bought for, when dated.
    pub epoch: Option<u64>,
}

/// What the buyer was asked for the whole quote.
#[derive(Debug, Clone, PartialEq)]
enum Asked {
    Msat(u64),
    Micro(u64, String),
}

fn asked(q: &MintQuote) -> Option<Asked> {
    let extra = q.extra_json.as_ref();
    if let Some(s) = extra
        .and_then(|e| e.get("amount_sats"))
        .and_then(Value::as_u64)
    {
        return Some(Asked::Msat(s * 1000));
    }
    if let Some(m) = extra
        .and_then(|e| e.get("amount_micro"))
        .and_then(Value::as_u64)
    {
        let coin = extra
            .and_then(|e| e.get("symbol"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| q.payment_method.to_string().to_uppercase());
        return Some(Asked::Micro(m, coin));
    }
    cdk::Bolt11Invoice::from_str(&q.request)
        .ok()?
        .amount_milli_satoshis()
        .map(Asked::Msat)
}

/// The sale quote `q` made, if it was paid for. `epoch`: the future epoch
/// it was bought for, if any.
pub fn sale_from_quote(q: &MintQuote, epoch: Option<u64>) -> Option<Sale> {
    if q.unit != tih_unit() {
        return None;
    }
    let tih = q.amount_paid().value();
    if tih == 0 {
        return None;
    }
    let first = q.payments.iter().min_by_key(|p| p.time);
    let id = first.map(|p| p.payment_id.as_str()).unwrap_or("");
    if q.payments
        .iter()
        .any(|p| p.payment_id.starts_with(TEST_PREFIX))
    {
        return None;
    }
    let ehash = id.starts_with(crate::ehash_swap::PAYMENT_PREFIX);
    let rail = if ehash {
        "ehash".to_string()
    } else if id.starts_with(crate::redeem_request::HELD_SATS_PREFIX) {
        "sats".to_string()
    } else {
        q.payment_method.to_string()
    };
    // Pro rata when paid short of the quote.
    let whole = q.amount.as_ref().map(|a| a.value()).unwrap_or(tih).max(1);
    let share = |x: u64| (x as u128 * tih.min(whole) as u128 / whole as u128) as u64;
    let (msat, usd_micro, coin) = match (!ehash).then(|| asked(q)).flatten() {
        Some(Asked::Msat(m)) => (Some(share(m)), None, None),
        Some(Asked::Micro(m, c)) => (None, Some(share(m)), Some(c)),
        None => (None, None, None),
    };
    Some(Sale {
        time_s: first.map(|p| p.time).unwrap_or(q.created_time),
        quote: q.id.to_string(),
        rail,
        tih,
        msat,
        usd_micro,
        coin,
        epoch,
    })
}

/// Totals over the sales since `since_s`.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct Totals {
    pub count: u64,
    pub tih: u64,
    pub msat: u64,
    /// TiH of the sales `msat` counts (known bitcoin amount), so
    /// `msat / msat_tih` is the bitcoin hashprice.
    pub msat_tih: u64,
    /// Stablecoin by symbol, micro units.
    pub usd_micro: std::collections::BTreeMap<String, u64>,
    /// TiH of the sales each `usd_micro` entry counts.
    pub usd_tih: std::collections::BTreeMap<String, u64>,
}

pub fn totals_since(sales: &[Sale], since_s: u64) -> Totals {
    let mut t = Totals::default();
    for s in sales.iter().filter(|s| s.time_s >= since_s) {
        t.count += 1;
        t.tih += s.tih;
        if let Some(m) = s.msat {
            t.msat += m;
            t.msat_tih += s.tih;
        }
        if let (Some(m), Some(c)) = (s.usd_micro, &s.coin) {
            *t.usd_micro.entry(c.clone()).or_default() += m;
            *t.usd_tih.entry(c.clone()).or_default() += s.tih;
        }
    }
    t
}

/// Every sale in `quotes`, newest first.
pub fn sales(quotes: &[MintQuote], epoch_of: impl Fn(&str) -> Option<u64>) -> Vec<Sale> {
    let mut out: Vec<Sale> = quotes
        .iter()
        .filter_map(|q| sale_from_quote(q, epoch_of(&q.id.to_string())))
        .collect();
    out.sort_by(|a, b| b.time_s.cmp(&a.time_s).then(b.quote.cmp(&a.quote)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdk::nuts::{CurrencyUnit, PaymentMethod};
    use cdk::Amount;
    use cdk_common::mint::IncomingPayment;
    use cdk_common::payment::PaymentIdentifier;

    fn quote(
        method: PaymentMethod,
        request: &str,
        amount: u64,
        paid: u64,
        payment_id: &str,
        extra: Option<Value>,
    ) -> MintQuote {
        let tih = |v| Amount::new(v, tih_unit());
        MintQuote::new(
            None,
            request.into(),
            tih_unit(),
            Some(tih(amount)),
            2_000,
            PaymentIdentifier::CustomId("x".into()),
            None,
            tih(paid),
            tih(paid),
            method,
            1_000,
            1_000,
            if paid > 0 {
                vec![IncomingPayment::new(tih(paid), payment_id.into(), 1_500)]
            } else {
                vec![]
            },
            vec![],
            extra,
        )
    }

    // A real bolt11 invoice for 250,000 sats (BOLT 11 test vector, 2500u).
    const INVOICE: &str = "lnbc2500u1pvjluezsp5zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygspp5qqqsyqcyq5rqwzqfqqqsyqcyq5rqwzqfqqqsyqcyq5rqwzqfqypqdq5xysxxatsyp3k7enxv4jsxqzpu9qrsgquk0rl77nj30yxdy8j9vdx85fkpmdla2087ne0xh8nhedh8w27kyke0lp53ut353s06fv3qfegext0eh0ymjpf39tuven09sam30g4vgpfna3rh";

    #[test]
    fn bolt11_sale_reads_the_invoice_amount() {
        let q = quote(PaymentMethod::BOLT11, INVOICE, 4, 4, "pay1", None);
        let s = sale_from_quote(&q, None).unwrap();
        assert_eq!(s.rail, "bolt11");
        assert_eq!(s.tih, 4);
        assert_eq!(s.msat, Some(250_000_000));
        assert_eq!(s.time_s, 1_500);
        assert_eq!((s.usd_micro, s.coin), (None, None));
    }

    #[test]
    fn short_payment_counts_pro_rata() {
        let q = quote(PaymentMethod::BOLT11, INVOICE, 4, 1, "pay1", None);
        assert_eq!(sale_from_quote(&q, None).unwrap().msat, Some(62_500_000));
    }

    #[test]
    fn onchain_and_stablecoin_use_the_quote_details() {
        let btc = quote(
            PaymentMethod::Custom("btc".into()),
            "bitcoin:bc1q?amount=0.0001",
            8,
            8,
            "tx",
            Some(serde_json::json!({ "amount_sats": 10_000 })),
        );
        assert_eq!(sale_from_quote(&btc, None).unwrap().msat, Some(10_000_000));
        let usdc = quote(
            PaymentMethod::Custom("usdc".into()),
            "ethereum:x",
            8,
            8,
            "tx",
            Some(serde_json::json!({ "amount_micro": 2_000_000, "symbol": "USDC" })),
        );
        let s = sale_from_quote(&usdc, Some(7)).unwrap();
        assert_eq!((s.msat, s.usd_micro), (None, Some(2_000_000)));
        assert_eq!(s.coin.as_deref(), Some("USDC"));
        assert_eq!(s.epoch, Some(7));
        // No symbol: the method names the coin.
        let usdt = quote(
            PaymentMethod::Custom("usdt".into()),
            "ethereum:x",
            8,
            8,
            "tx",
            Some(serde_json::json!({ "amount_micro": 1 })),
        );
        assert_eq!(
            sale_from_quote(&usdt, None).unwrap().coin.as_deref(),
            Some("USDT")
        );
    }

    #[test]
    fn ehash_held_sats_tests_unpaid_and_other_units() {
        // Ehash pays in work: the placeholder invoice is not money in.
        let e = quote(PaymentMethod::BOLT11, INVOICE, 4, 4, "ehash-ab", None);
        let s = sale_from_quote(&e, None).unwrap();
        assert_eq!((s.rail.as_str(), s.msat), ("ehash", None));
        let h = quote(PaymentMethod::BOLT11, INVOICE, 4, 4, "sats-ab", None);
        let s = sale_from_quote(&h, None).unwrap();
        assert_eq!((s.rail.as_str(), s.msat), ("sats", Some(250_000_000)));
        let t = quote(
            PaymentMethod::BOLT11,
            INVOICE,
            4,
            4,
            "operator-test-1",
            None,
        );
        assert_eq!(sale_from_quote(&t, None), None);
        let u = quote(PaymentMethod::BOLT11, INVOICE, 4, 0, "", None);
        assert_eq!(sale_from_quote(&u, None), None);
        let mut sat = quote(PaymentMethod::BOLT11, INVOICE, 4, 4, "p", None);
        sat.unit = CurrencyUnit::Sat;
        assert_eq!(sale_from_quote(&sat, None), None);
        // Unreadable request: sold, money unknown.
        let x = quote(PaymentMethod::BOLT11, "nonsense", 4, 4, "p", None);
        assert_eq!(sale_from_quote(&x, None).unwrap().msat, None);
    }

    #[test]
    fn sales_sort_newest_first_and_total() {
        let a = quote(PaymentMethod::BOLT11, INVOICE, 4, 4, "a", None);
        let mut b = quote(
            PaymentMethod::Custom("usdt".into()),
            "x",
            2,
            2,
            "b",
            Some(serde_json::json!({ "amount_micro": 5, "symbol": "USDT" })),
        );
        b.payments[0].time = 3_000;
        let mut e = quote(PaymentMethod::BOLT11, INVOICE, 16, 16, "ehash-c", None);
        e.payments[0].time = 1_200;
        let list = sales(&[a, b, e], |_| None);
        assert_eq!(list[0].rail, "usdt");
        assert_eq!(list[1].rail, "bolt11");
        assert_eq!(list[2].rail, "ehash");
        let t = totals_since(&list, 0);
        assert_eq!((t.count, t.tih, t.msat), (3, 22, 250_000_000));
        // Hashprice bases leave out sales with no known amount (ehash).
        assert_eq!(t.msat_tih, 4);
        assert_eq!(t.usd_micro.get("USDT"), Some(&5));
        assert_eq!(t.usd_tih.get("USDT"), Some(&2));
        assert_eq!(totals_since(&list, 2_000).count, 1);
    }
}
