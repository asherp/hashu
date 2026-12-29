//! Selling `TiH` over a payment rail. ARCHITECTURE.md §5.1.
//!
//! cdk ties every payment backend to one unit, and it records a payment by
//! converting the backend's reported amount into the quote's unit. It can
//! convert sats to msat but not sats to `TiH`. So a rail that settles in
//! sats (or micro-USDT) cannot be registered for `TiH` as is.
//!
//! [`TihIssuer`] closes that gap. It wraps a rail-native backend (for
//! Lightning: any cdk backend in sats, such as `cdk-lnd`, `cdk-cln` or
//! `cdk-ldk-node`) and registers in its place for unit `TiH`:
//!
//! - **mint quote**: the buyer asks for `N` TiH. The issuer prices `N` with
//!   its [`TihPricer`], asks the inner backend for a payment request in the
//!   rail's unit (a bolt11 invoice for that many sats), and remembers the
//!   lookup id → `N` TiH.
//! - **payment received**: the inner backend reports sats. The issuer
//!   translates that into `TiH` for the quote (capped at `N`, pro rata if
//!   short), so cdk sees a payment in the quote's own unit.
//! - **outgoing**: refused. A Hashu mint sells computation and never pays
//!   out bitcoin (ARCHITECTURE.md §1), so `TiH` can't be melted to a rail.
//!
//! A quote filled from shared mine miners' offers ([`TihPricer::price_quote`]
//! returns fills) is handed out only once a [`SaleRecorder`] has held its
//! fills, and the recorder is told when it is paid in full, so a miner's
//! sale is never unrecorded.
//!
//! Limitation: the lookup id → TiH book is in memory. A quote created before
//! a restart and paid after it is not credited automatically.

use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use cdk::cdk_payment::{
    CreateIncomingPaymentResponse, DynMintPayment, Error, Event, IncomingPaymentOptions,
    MakePaymentResponse, MintPayment, OutgoingPaymentOptions, PaymentIdentifier,
    PaymentQuoteResponse, SettingsResponse, WaitPaymentResponse,
};
use cdk::nuts::CurrencyUnit;
use cdk::Amount;
use futures::stream::{BoxStream, StreamExt};

use crate::offers::Fill;
use crate::pricing::TihPricer;

/// Book entries are pruned this long after their quote expires.
const BOOK_GRACE_SECS: u64 = 24 * 3600;

/// Error text for every outgoing call.
pub const NO_PAYOUTS: &str = "TiH is redeemed for hashrate only; this mint does not pay out";

/// The `TiH` unit as cdk holds it: lowercase `tih`.
///
/// cdk serializes units in lowercase (NUT-01 units are lowercase on the
/// wire) and parses them as written, so anything that went through JSON,
/// including cdk's own stored mint info, compares as `Custom("tih")`.
/// `Custom("TiH")` (and `CurrencyUnit::custom`, which uppercases) would
/// never match it.
pub fn tih_unit() -> CurrencyUnit {
    CurrencyUnit::Custom(hashu_core::denom::UNIT_TIH.to_lowercase().into())
}

/// Keeps the miners' sales a quote makes (a shared mine's books).
#[async_trait]
pub trait SaleRecorder: Send + Sync + Debug {
    /// Hold `fills` for quote `quote` (priced `price` in the rail's unit)
    /// until it is paid or expires at `expiry` (Unix seconds). An error
    /// refuses the quote.
    async fn hold(
        &self,
        quote: &str,
        amount_tih: u64,
        price: u64,
        fills: &[Fill],
        expiry: Option<u64>,
    ) -> Result<(), String>;

    /// Quote `quote` was paid in full: its held fills are sold. Called
    /// once or more per payment; must be idempotent.
    async fn paid(&self, quote: &str);
}

/// What a mint quote sold, kept until its payment arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sale {
    amount_tih: u64,
    /// Miners' fills were held for it ([`SaleRecorder::hold`]).
    held: bool,
    /// Price in the rail's unit.
    price: Amount<CurrencyUnit>,
    /// Unix expiry of the quote, if known.
    expiry: Option<u64>,
}

#[derive(Debug, Default)]
struct Book(Mutex<HashMap<PaymentIdentifier, Sale>>);

impl Book {
    fn insert(&self, id: PaymentIdentifier, sale: Sale) {
        let now = unix_now();
        let mut book = self.0.lock().expect("book lock");
        book.retain(|_, s| s.expiry.is_none_or(|e| e + BOOK_GRACE_SECS > now));
        book.insert(id, sale);
    }

    fn get(&self, id: &PaymentIdentifier) -> Option<Sale> {
        self.0.lock().expect("book lock").get(id).cloned()
    }

    /// Re-denominate a rail payment in `TiH`, or `None` if it isn't one of
    /// ours or is too small to buy a single `TiH`. The flag: it paid in
    /// full a quote with held fills.
    fn translate(&self, payment: WaitPaymentResponse) -> Option<(WaitPaymentResponse, bool)> {
        let Some(sale) = self.get(&payment.payment_identifier) else {
            tracing::warn!(
                id = ?payment.payment_identifier,
                "payment for an unknown TiH quote; not credited"
            );
            return None;
        };
        let paid = match payment.payment_amount.convert_to(sale.price.unit()) {
            Ok(a) => a.value(),
            Err(e) => {
                tracing::error!(
                    id = ?payment.payment_identifier,
                    "payment unit {} does not match price unit {}: {e}",
                    payment.payment_amount.unit(),
                    sale.price.unit()
                );
                return None;
            }
        };
        let tih = tih_for(paid, sale.price.value(), sale.amount_tih);
        if tih == 0 {
            tracing::warn!(
                id = ?payment.payment_identifier,
                paid,
                price = sale.price.value(),
                "payment too small for 1 TiH; not credited"
            );
            return None;
        }
        let sold = sale.held && tih == sale.amount_tih;
        Some((
            WaitPaymentResponse {
                payment_identifier: payment.payment_identifier,
                payment_amount: Amount::new(tih, tih_unit()),
                payment_id: payment.payment_id,
            },
            sold,
        ))
    }
}

/// TiH earned by paying `paid` toward a quote of `amount_tih` priced at
/// `price`: all of it once paid in full, pro rata (rounded down) before.
fn tih_for(paid: u64, price: u64, amount_tih: u64) -> u64 {
    if price == 0 || paid >= price {
        return amount_tih;
    }
    ((paid as u128 * amount_tih as u128) / price as u128) as u64
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A `TiH` payment backend over a rail-native backend. See the module docs.
pub struct TihIssuer {
    pricer: Arc<dyn TihPricer>,
    rail: DynMintPayment,
    rail_unit: CurrencyUnit,
    book: Arc<Book>,
    recorder: Option<Arc<dyn SaleRecorder>>,
}

impl Debug for TihIssuer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TihIssuer")
            .field("pricer", &self.pricer)
            .field("rail_unit", &self.rail_unit)
            .finish_non_exhaustive()
    }
}

impl TihIssuer {
    /// `rail` is the rail-native backend, and `rail_unit` the unit `pricer`
    /// prices in (e.g. `CurrencyUnit::Sat` for Lightning).
    pub fn new(pricer: Arc<dyn TihPricer>, rail: DynMintPayment, rail_unit: CurrencyUnit) -> Self {
        Self {
            pricer,
            rail,
            rail_unit,
            book: Arc::default(),
            recorder: None,
        }
    }

    /// Keep miners' sales with `recorder`; without one, quotes the pricer
    /// fills from miners' offers are refused.
    pub fn with_recorder(mut self, recorder: Arc<dyn SaleRecorder>) -> Self {
        self.recorder = Some(recorder);
        self
    }

    /// Price `amount` (which must be in `TiH`) on the rail, with the
    /// miners' fills it sells.
    fn price(
        &self,
        amount: &Amount<CurrencyUnit>,
    ) -> Result<(Amount<CurrencyUnit>, Vec<Fill>), Error> {
        if *amount.unit() != tih_unit() {
            return Err(Error::UnsupportedUnit);
        }
        let p = self
            .pricer
            .price_quote(amount.value())
            .map_err(|e| Error::Custom(format!("cannot price {} TiH: {e}", amount.value())))?;
        if !p.fills.is_empty() && self.recorder.is_none() {
            return Err(Error::Custom(
                "this rail cannot record miners' sales; try Lightning".into(),
            ));
        }
        Ok((Amount::new(p.price, self.rail_unit.clone()), p.fills))
    }

    async fn sold(recorder: &Option<Arc<dyn SaleRecorder>>, id: &PaymentIdentifier) {
        if let Some(r) = recorder {
            r.paid(&id.to_string()).await;
        }
    }
}

#[async_trait]
impl MintPayment for TihIssuer {
    type Err = Error;

    async fn start(&self) -> Result<(), Self::Err> {
        self.rail.start().await
    }

    async fn stop(&self) -> Result<(), Self::Err> {
        self.rail.stop().await
    }

    async fn get_settings(&self) -> Result<SettingsResponse, Self::Err> {
        let rail = self.rail.get_settings().await?;
        Ok(SettingsResponse {
            unit: hashu_core::denom::UNIT_TIH.to_string(),
            // Quotes must name an amount to be priced, and MPP is a melt
            // feature, which TiH doesn't offer over a rail.
            bolt11: rail.bolt11.map(|b| cdk::cdk_payment::Bolt11Settings {
                mpp: false,
                amountless: false,
                invoice_description: b.invoice_description,
            }),
            // Bolt12 offers are reusable and amountless by nature, so a
            // locked-in hashprice doesn't fit them. Not offered.
            bolt12: None,
            onchain: None,
            custom: rail.custom,
        })
    }

    async fn create_incoming_payment_request(
        &self,
        options: IncomingPaymentOptions,
    ) -> Result<CreateIncomingPaymentResponse, Self::Err> {
        let (rail_options, amount_tih, (price, fills), expiry) = match options {
            IncomingPaymentOptions::Bolt11(mut o) => {
                let amount_tih = o.amount.value();
                let (price, fills) = self.price(&o.amount)?;
                o.amount = price.clone();
                o.description
                    .get_or_insert_with(|| format!("Hashu: {amount_tih} TiH"));
                let expiry = o.unix_expiry;
                (
                    IncomingPaymentOptions::Bolt11(o),
                    amount_tih,
                    (price, fills),
                    expiry,
                )
            }
            IncomingPaymentOptions::Custom(mut o) => {
                let Some(amount) = o.amount.as_ref() else {
                    return Err(Error::Custom("a TiH quote must name an amount".into()));
                };
                let amount_tih = amount.value();
                let (price, fills) = self.price(amount)?;
                o.amount = Some(price.clone());
                let expiry = o.unix_expiry;
                (
                    IncomingPaymentOptions::Custom(o),
                    amount_tih,
                    (price, fills),
                    expiry,
                )
            }
            IncomingPaymentOptions::Bolt12(_) | IncomingPaymentOptions::Onchain(_) => {
                return Err(Error::UnsupportedPaymentOption)
            }
        };

        let response = self
            .rail
            .create_incoming_payment_request(rail_options)
            .await?;
        let expiry = response.expiry.or(expiry);
        let held = !fills.is_empty();
        if let (true, Some(r)) = (held, &self.recorder) {
            r.hold(
                &response.request_lookup_id.to_string(),
                amount_tih,
                price.value(),
                &fills,
                expiry,
            )
            .await
            .map_err(|e| Error::Custom(format!("cannot sell from miners' offers now: {e}")))?;
        }
        tracing::info!(
            amount_tih,
            price = %price.display_with_unit(),
            id = ?response.request_lookup_id,
            miners = fills.len(),
            "TiH mint quote priced"
        );
        self.book.insert(
            response.request_lookup_id.clone(),
            Sale {
                amount_tih,
                held,
                price,
                expiry,
            },
        );
        Ok(response)
    }

    async fn get_payment_quote(
        &self,
        _unit: &CurrencyUnit,
        _options: OutgoingPaymentOptions,
    ) -> Result<PaymentQuoteResponse, Self::Err> {
        Err(Error::Custom(NO_PAYOUTS.into()))
    }

    async fn make_payment(
        &self,
        _unit: &CurrencyUnit,
        _options: OutgoingPaymentOptions,
    ) -> Result<MakePaymentResponse, Self::Err> {
        Err(Error::Custom(NO_PAYOUTS.into()))
    }

    async fn wait_payment_event(&self) -> Result<BoxStream<'static, Event>, Self::Err> {
        let book = self.book.clone();
        let recorder = self.recorder.clone();
        let events = self.rail.wait_payment_event().await?;
        Ok(events
            .filter_map(move |event| {
                // TiH never pays out over a rail, so outgoing payment
                // events can't belong to a TiH melt: drop them.
                let translated = match event {
                    Event::PaymentReceived(payment) => book.translate(payment),
                    _ => None,
                };
                let recorder = recorder.clone();
                async move {
                    let (p, sold) = translated?;
                    if sold {
                        Self::sold(&recorder, &p.payment_identifier).await;
                    }
                    Some(Event::PaymentReceived(p))
                }
            })
            .boxed())
    }

    fn is_payment_event_stream_active(&self) -> bool {
        self.rail.is_payment_event_stream_active()
    }

    fn cancel_payment_event_stream(&self) {
        self.rail.cancel_payment_event_stream()
    }

    async fn check_incoming_payment_status(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<Vec<WaitPaymentResponse>, Self::Err> {
        if self.book.get(payment_identifier).is_none() {
            return Ok(Vec::new());
        }
        let payments = self
            .rail
            .check_incoming_payment_status(payment_identifier)
            .await?;
        let mut out = Vec::new();
        for (p, sold) in payments.into_iter().filter_map(|p| self.book.translate(p)) {
            if sold {
                Self::sold(&self.recorder, &p.payment_identifier).await;
            }
            out.push(p);
        }
        Ok(out)
    }

    async fn check_outgoing_payment(
        &self,
        _payment_identifier: &PaymentIdentifier,
    ) -> Result<MakePaymentResponse, Self::Err> {
        Err(Error::Custom(NO_PAYOUTS.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pricing::PricingError;
    use cdk::cdk_payment::{Bolt11IncomingPaymentOptions, CustomIncomingPaymentOptions};

    /// Two sats per TiH, or no price at all.
    #[derive(Debug)]
    struct FixedPricer(Option<u64>);

    impl TihPricer for FixedPricer {
        fn price(&self, amount_tih: u64) -> Result<u64, PricingError> {
            self.0
                .map(|per| per * amount_tih)
                .ok_or(PricingError::NoPrice)
        }
    }

    /// Records what the issuer asked the rail for, and replays payments.
    #[derive(Default)]
    struct FakeRail {
        asked: Mutex<Vec<IncomingPaymentOptions>>,
        paid: Mutex<Vec<WaitPaymentResponse>>,
    }

    const HASH: [u8; 32] = [7; 32];

    #[async_trait]
    impl MintPayment for FakeRail {
        type Err = Error;
        async fn get_settings(&self) -> Result<SettingsResponse, Error> {
            Ok(SettingsResponse {
                unit: "sat".into(),
                bolt11: Some(cdk::cdk_payment::Bolt11Settings {
                    mpp: true,
                    amountless: true,
                    invoice_description: true,
                }),
                bolt12: Some(cdk::cdk_payment::Bolt12Settings {
                    amountless: true,
                    invoice_description: true,
                }),
                onchain: None,
                custom: HashMap::new(),
            })
        }
        async fn create_incoming_payment_request(
            &self,
            options: IncomingPaymentOptions,
        ) -> Result<CreateIncomingPaymentResponse, Error> {
            self.asked.lock().unwrap().push(options);
            Ok(CreateIncomingPaymentResponse {
                request_lookup_id: PaymentIdentifier::PaymentHash(HASH),
                request: "lntb1fake".into(),
                expiry: None,
                extra_json: None,
            })
        }
        async fn get_payment_quote(
            &self,
            _: &CurrencyUnit,
            _: OutgoingPaymentOptions,
        ) -> Result<PaymentQuoteResponse, Error> {
            unreachable!("issuer must not forward outgoing calls")
        }
        async fn make_payment(
            &self,
            _: &CurrencyUnit,
            _: OutgoingPaymentOptions,
        ) -> Result<MakePaymentResponse, Error> {
            unreachable!("issuer must not forward outgoing calls")
        }
        async fn wait_payment_event(&self) -> Result<BoxStream<'static, Event>, Error> {
            let paid = self.paid.lock().unwrap().clone();
            Ok(futures::stream::iter(paid.into_iter().map(Event::PaymentReceived)).boxed())
        }
        fn is_payment_event_stream_active(&self) -> bool {
            true
        }
        fn cancel_payment_event_stream(&self) {}
        async fn check_incoming_payment_status(
            &self,
            id: &PaymentIdentifier,
        ) -> Result<Vec<WaitPaymentResponse>, Error> {
            Ok(self
                .paid
                .lock()
                .unwrap()
                .iter()
                .filter(|p| &p.payment_identifier == id)
                .cloned()
                .collect())
        }
        async fn check_outgoing_payment(
            &self,
            _: &PaymentIdentifier,
        ) -> Result<MakePaymentResponse, Error> {
            unreachable!("issuer must not forward outgoing calls")
        }
    }

    fn issuer(per_pih: Option<u64>) -> (TihIssuer, Arc<FakeRail>) {
        let rail = Arc::new(FakeRail::default());
        let issuer = TihIssuer::new(
            Arc::new(FixedPricer(per_pih)),
            rail.clone(),
            CurrencyUnit::Sat,
        );
        (issuer, rail)
    }

    fn bolt11(amount: Amount<CurrencyUnit>) -> IncomingPaymentOptions {
        IncomingPaymentOptions::Bolt11(Bolt11IncomingPaymentOptions {
            description: None,
            amount,
            unix_expiry: Some(unix_now() + 600),
        })
    }

    fn tih(n: u64) -> Amount<CurrencyUnit> {
        Amount::new(n, tih_unit())
    }

    fn paid(amount: Amount<CurrencyUnit>) -> WaitPaymentResponse {
        WaitPaymentResponse {
            payment_identifier: PaymentIdentifier::PaymentHash(HASH),
            payment_amount: amount,
            payment_id: "p1".into(),
        }
    }

    /// Two sats per TiH, all of it sold by miner "alice".
    #[derive(Debug)]
    struct MinerPricer;

    impl TihPricer for MinerPricer {
        fn price(&self, amount_tih: u64) -> Result<u64, PricingError> {
            Ok(2 * amount_tih)
        }
        fn price_quote(&self, amount_tih: u64) -> Result<crate::pricing::Priced, PricingError> {
            Ok(crate::pricing::Priced {
                price: 2 * amount_tih,
                fills: vec![Fill {
                    miner: "alice".into(),
                    tih: amount_tih,
                    ask_sats_per_eih: 600,
                    msat: 1,
                }],
            })
        }
    }

    /// Keeps what it is told; refuses holds when `refuse`.
    #[derive(Debug, Default)]
    struct Recorder {
        refuse: bool,
        held: Mutex<Vec<(String, u64, u64, usize)>>,
        paid: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl SaleRecorder for Recorder {
        async fn hold(
            &self,
            quote: &str,
            amount_tih: u64,
            price: u64,
            fills: &[Fill],
            _expiry: Option<u64>,
        ) -> Result<(), String> {
            if self.refuse {
                return Err("database down".into());
            }
            self.held
                .lock()
                .unwrap()
                .push((quote.into(), amount_tih, price, fills.len()));
            Ok(())
        }
        async fn paid(&self, quote: &str) {
            self.paid.lock().unwrap().push(quote.into());
        }
    }

    fn miner_issuer(recorder: Option<Arc<Recorder>>) -> (TihIssuer, Arc<FakeRail>) {
        let rail = Arc::new(FakeRail::default());
        let mut issuer = TihIssuer::new(Arc::new(MinerPricer), rail.clone(), CurrencyUnit::Sat);
        if let Some(r) = recorder {
            issuer = issuer.with_recorder(r);
        }
        (issuer, rail)
    }

    #[tokio::test]
    async fn miners_sales_are_held_then_sold_when_paid_in_full() {
        let rec = Arc::new(Recorder::default());
        let (i, rail) = miner_issuer(Some(rec.clone()));
        i.create_incoming_payment_request(bolt11(tih(10)))
            .await
            .unwrap();
        let id = PaymentIdentifier::PaymentHash(HASH).to_string();
        assert_eq!(*rec.held.lock().unwrap(), [(id.clone(), 10, 20, 1)]);
        // Half paid: credited pro rata, not sold.
        rail.paid
            .lock()
            .unwrap()
            .push(paid(Amount::new(10, CurrencyUnit::Sat)));
        let got = i
            .check_incoming_payment_status(&PaymentIdentifier::PaymentHash(HASH))
            .await
            .unwrap();
        assert_eq!(got[0].payment_amount, tih(5));
        assert!(rec.paid.lock().unwrap().is_empty());
        // Paid in full, seen by the stream and by a status check.
        rail.paid.lock().unwrap()[0] = paid(Amount::new(20, CurrencyUnit::Sat));
        let events: Vec<Event> = i.wait_payment_event().await.unwrap().collect().await;
        assert_eq!(events.len(), 1);
        i.check_incoming_payment_status(&PaymentIdentifier::PaymentHash(HASH))
            .await
            .unwrap();
        assert_eq!(*rec.paid.lock().unwrap(), [id.clone(), id]);
    }

    #[tokio::test]
    async fn miners_sales_need_a_recorder_that_takes_them() {
        let (i, rail) = miner_issuer(None);
        let e = i
            .create_incoming_payment_request(bolt11(tih(10)))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("Lightning"), "{e}");
        assert!(rail.asked.lock().unwrap().is_empty());

        let rec = Arc::new(Recorder {
            refuse: true,
            ..Default::default()
        });
        let (i, _) = miner_issuer(Some(rec));
        let e = i
            .create_incoming_payment_request(bolt11(tih(10)))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("database down"), "{e}");
        // Nothing to credit: the quote was never handed out.
        assert!(i.book.get(&PaymentIdentifier::PaymentHash(HASH)).is_none());
    }

    #[tokio::test]
    async fn the_mines_own_stock_records_nothing() {
        let rec = Arc::new(Recorder::default());
        let (i, rail) = issuer(Some(2));
        let i = i.with_recorder(rec.clone());
        i.create_incoming_payment_request(bolt11(tih(10)))
            .await
            .unwrap();
        rail.paid
            .lock()
            .unwrap()
            .push(paid(Amount::new(20, CurrencyUnit::Sat)));
        i.check_incoming_payment_status(&PaymentIdentifier::PaymentHash(HASH))
            .await
            .unwrap();
        assert!(rec.held.lock().unwrap().is_empty());
        assert!(rec.paid.lock().unwrap().is_empty());
    }

    #[test]
    fn tih_for_is_full_once_paid_and_pro_rata_before() {
        assert_eq!(tih_for(20, 20, 10), 10);
        assert_eq!(tih_for(25, 20, 10), 10);
        assert_eq!(tih_for(10, 20, 10), 5);
        assert_eq!(tih_for(1, 20, 10), 0);
    }

    #[tokio::test]
    async fn settings_are_tih_bolt11_with_amount_and_no_bolt12() {
        let (i, _) = issuer(Some(2));
        let s = i.get_settings().await.unwrap();
        assert_eq!(s.unit, "TiH");
        let b = s.bolt11.unwrap();
        assert!(!b.amountless && !b.mpp && b.invoice_description);
        assert!(s.bolt12.is_none());
    }

    #[tokio::test]
    async fn bolt11_quote_for_tih_asks_rail_for_priced_sats() {
        let (i, rail) = issuer(Some(2));
        let r = i
            .create_incoming_payment_request(bolt11(tih(10)))
            .await
            .unwrap();
        assert_eq!(r.request, "lntb1fake");

        let asked = rail.asked.lock().unwrap();
        let IncomingPaymentOptions::Bolt11(o) = &asked[0] else {
            panic!("expected bolt11");
        };
        assert_eq!(o.amount, Amount::new(20, CurrencyUnit::Sat));
        assert_eq!(o.description.as_deref(), Some("Hashu: 10 TiH"));
    }

    #[tokio::test]
    async fn custom_quote_is_priced_too() {
        let (i, rail) = issuer(Some(3));
        let opts = IncomingPaymentOptions::Custom(Box::new(CustomIncomingPaymentOptions {
            method: "usdt".into(),
            description: None,
            amount: Some(tih(4)),
            unix_expiry: None,
            extra_json: None,
            quote_id: cdk::mint::QuoteId::new(),
            pubkey: None,
        }));
        i.create_incoming_payment_request(opts).await.unwrap();
        let asked = rail.asked.lock().unwrap();
        let IncomingPaymentOptions::Custom(o) = &asked[0] else {
            panic!("expected custom");
        };
        assert_eq!(o.amount, Some(Amount::new(12, CurrencyUnit::Sat)));
    }

    #[tokio::test]
    async fn quote_refuses_other_units_bolt12_and_missing_price() {
        let (i, rail) = issuer(Some(2));
        let sats = Amount::new(10, CurrencyUnit::Sat);
        assert!(i
            .create_incoming_payment_request(bolt11(sats))
            .await
            .is_err());
        let b12 = IncomingPaymentOptions::Bolt12(Box::default());
        assert!(i.create_incoming_payment_request(b12).await.is_err());

        let (no_price, _) = issuer(None);
        assert!(no_price
            .create_incoming_payment_request(bolt11(tih(1)))
            .await
            .is_err());
        assert!(rail.asked.lock().unwrap().is_empty());
        // The issuer only takes payments in; it never pays out.
        let pay = || {
            OutgoingPaymentOptions::Custom(Box::new(
                cdk::cdk_payment::CustomOutgoingPaymentOptions {
                    method: "bolt11".into(),
                    request: "lnbc1".into(),
                    amount: None,
                    max_fee_amount: None,
                    timeout_secs: None,
                    melt_options: None,
                    extra_json: None,
                    quote_id: cdk::mint::QuoteId::new(),
                },
            ))
        };
        assert!(i.get_payment_quote(&tih_unit(), pay()).await.is_err());
        assert!(i.make_payment(&tih_unit(), pay()).await.is_err());
    }

    #[tokio::test]
    async fn payment_events_are_reported_in_tih() {
        let (i, rail) = issuer(Some(2));
        i.create_incoming_payment_request(bolt11(tih(10)))
            .await
            .unwrap();
        // LN backends commonly report msat.
        rail.paid
            .lock()
            .unwrap()
            .push(paid(Amount::new(20_000, CurrencyUnit::Msat)));

        let events: Vec<Event> = i.wait_payment_event().await.unwrap().collect().await;
        assert_eq!(events.len(), 1);
        let Event::PaymentReceived(p) = &events[0] else {
            panic!("expected a received payment")
        };
        assert_eq!(p.payment_amount, tih(10));
        assert_eq!(p.payment_id, "p1");
    }

    #[tokio::test]
    async fn check_reports_tih_and_drops_unknown_or_dust() {
        let (i, rail) = issuer(Some(2));
        let id = PaymentIdentifier::PaymentHash(HASH);

        // Unknown quote: nothing, even if the rail saw a payment.
        rail.paid
            .lock()
            .unwrap()
            .push(paid(Amount::new(20, CurrencyUnit::Sat)));
        assert!(i
            .check_incoming_payment_status(&id)
            .await
            .unwrap()
            .is_empty());

        i.create_incoming_payment_request(bolt11(tih(10)))
            .await
            .unwrap();
        let got = i.check_incoming_payment_status(&id).await.unwrap();
        assert_eq!(got[0].payment_amount, tih(10));

        // Paying 1 sat of a 20 sat price for 10 TiH buys nothing.
        rail.paid.lock().unwrap()[0] = paid(Amount::new(1, CurrencyUnit::Sat));
        assert!(i
            .check_incoming_payment_status(&id)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn never_pays_out() {
        let (i, _) = issuer(Some(2));
        let id = PaymentIdentifier::PaymentHash(HASH);
        let err = i.check_outgoing_payment(&id).await.unwrap_err();
        assert!(err.to_string().contains("does not pay out"));
    }

    /// Payment events for unknown quotes, in a unit the price can't be
    /// read in, or too small for 1 TiH are dropped, not credited.
    #[tokio::test]
    async fn unusable_payment_events_are_dropped() {
        let (i, rail) = issuer(Some(2));
        assert!(format!("{i:?}").contains("TihIssuer"));
        // Not quoted yet.
        rail.paid
            .lock()
            .unwrap()
            .push(paid(Amount::new(20, CurrencyUnit::Sat)));
        let events: Vec<Event> = i.wait_payment_event().await.unwrap().collect().await;
        assert!(events.is_empty());
        i.create_incoming_payment_request(bolt11(tih(10)))
            .await
            .unwrap();
        for amount in [
            Amount::new(20, CurrencyUnit::Usd),
            Amount::new(1, CurrencyUnit::Sat),
        ] {
            rail.paid.lock().unwrap()[0] = paid(amount);
            let events: Vec<Event> = i.wait_payment_event().await.unwrap().collect().await;
            assert!(events.is_empty());
        }
        assert!(i.is_payment_event_stream_active());
        i.cancel_payment_event_stream();
    }
}
