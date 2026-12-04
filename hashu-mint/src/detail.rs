//! Keep payment backends' refusals readable to wallets.
//!
//! cdk 0.18 answers every payment-backend error with the fixed detail
//! "Payment backend error", so a wallet would no longer see why Hashu
//! refused a quote (rigs down, unencrypted pool, below the floor, ...).
//! [`public`] wraps a backend so its error text is noted for the request
//! being served, and [`scope`] runs a request with a place to note it.
//! The HTTP layer then puts the text back in place of cdk's fixed detail
//! (see [`restore`]).

use std::cell::RefCell;
use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use cdk::cdk_payment::{
    CreateIncomingPaymentResponse, DynMintPayment, Error, IncomingPaymentOptions,
    MakePaymentResponse, MintPayment, OutgoingPaymentOptions, PaymentIdentifier,
    PaymentQuoteResponse, SettingsResponse, WaitPaymentResponse,
};
use cdk::nuts::CurrencyUnit;
use futures::stream::BoxStream;

/// What cdk answers in place of a payment backend's own error.
pub const HIDDEN: &str = "Payment backend error";

tokio::task_local! {
    static NOTED: RefCell<Option<String>>;
}

/// Run `f` with a place to note a backend's refusal; returns what `f`
/// returned and the last refusal noted while it ran.
pub async fn scope<F: Future>(f: F) -> (F::Output, Option<String>) {
    NOTED
        .scope(RefCell::new(None), async move {
            let out = f.await;
            let noted = NOTED.with(|n| n.borrow_mut().take());
            (out, noted)
        })
        .await
}

fn note<T>(r: Result<T, Error>) -> Result<T, Error> {
    if let Err(e) = &r {
        // Outside a request scope (background tasks) there is no one to tell.
        let _ = NOTED.try_with(|n| *n.borrow_mut() = Some(e.to_string()));
    }
    r
}

/// Swap cdk's fixed detail for the noted refusal in a NUT-00 error body.
/// Returns `None` when the body is not that error.
pub fn restore(body: &[u8], noted: &str) -> Option<Vec<u8>> {
    let mut v: serde_json::Value = serde_json::from_slice(body).ok()?;
    if v.get("detail")?.as_str()? != HIDDEN {
        return None;
    }
    v["detail"] = serde_json::Value::String(noted.to_string());
    serde_json::to_vec(&v).ok()
}

/// `inner`, with its refusals noted for [`scope`].
pub fn public<P>(inner: P) -> DynMintPayment
where
    P: MintPayment<Err = Error> + Send + Sync + 'static,
{
    Arc::new(Public(Arc::new(inner)))
}

struct Public(DynMintPayment);

#[async_trait]
impl MintPayment for Public {
    type Err = Error;

    async fn start(&self) -> Result<(), Error> {
        self.0.start().await
    }

    async fn stop(&self) -> Result<(), Error> {
        self.0.stop().await
    }

    async fn get_settings(&self) -> Result<SettingsResponse, Error> {
        self.0.get_settings().await
    }

    async fn create_incoming_payment_request(
        &self,
        options: IncomingPaymentOptions,
    ) -> Result<CreateIncomingPaymentResponse, Error> {
        note(self.0.create_incoming_payment_request(options).await)
    }

    async fn get_payment_quote(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<PaymentQuoteResponse, Error> {
        note(self.0.get_payment_quote(unit, options).await)
    }

    async fn make_payment(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<MakePaymentResponse, Error> {
        note(self.0.make_payment(unit, options).await)
    }

    async fn wait_payment_event(
        &self,
    ) -> Result<BoxStream<'static, cdk::cdk_payment::Event>, Error> {
        self.0.wait_payment_event().await
    }

    fn is_payment_event_stream_active(&self) -> bool {
        self.0.is_payment_event_stream_active()
    }

    fn cancel_payment_event_stream(&self) {
        self.0.cancel_payment_event_stream()
    }

    async fn check_incoming_payment_status(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<Vec<WaitPaymentResponse>, Error> {
        self.0
            .check_incoming_payment_status(payment_identifier)
            .await
    }

    async fn check_outgoing_payment(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<MakePaymentResponse, Error> {
        self.0.check_outgoing_payment(payment_identifier).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A backend that refuses every quote with its own reason.
    struct Refuser;

    #[async_trait]
    impl MintPayment for Refuser {
        type Err = Error;
        async fn get_settings(&self) -> Result<SettingsResponse, Error> {
            Err(Error::Custom("no settings".into()))
        }
        async fn create_incoming_payment_request(
            &self,
            _: IncomingPaymentOptions,
        ) -> Result<CreateIncomingPaymentResponse, Error> {
            Err(Error::Custom("sold out".into()))
        }
        async fn get_payment_quote(
            &self,
            _: &CurrencyUnit,
            _: OutgoingPaymentOptions,
        ) -> Result<PaymentQuoteResponse, Error> {
            Err(Error::Custom("rigs down".into()))
        }
        async fn make_payment(
            &self,
            _: &CurrencyUnit,
            _: OutgoingPaymentOptions,
        ) -> Result<MakePaymentResponse, Error> {
            Err(Error::Custom("no payouts".into()))
        }
        async fn wait_payment_event(
            &self,
        ) -> Result<BoxStream<'static, cdk::cdk_payment::Event>, Error> {
            Err(Error::Custom("no events".into()))
        }
        fn is_payment_event_stream_active(&self) -> bool {
            true
        }
        fn cancel_payment_event_stream(&self) {}
        async fn check_incoming_payment_status(
            &self,
            _: &PaymentIdentifier,
        ) -> Result<Vec<WaitPaymentResponse>, Error> {
            Ok(Vec::new())
        }
        async fn check_outgoing_payment(
            &self,
            _: &PaymentIdentifier,
        ) -> Result<MakePaymentResponse, Error> {
            Err(Error::Custom("unknown".into()))
        }
    }

    fn outgoing() -> OutgoingPaymentOptions {
        OutgoingPaymentOptions::Custom(Box::new(cdk::cdk_payment::CustomOutgoingPaymentOptions {
            method: "hashrate".into(),
            request: "{}".into(),
            amount: None,
            max_fee_amount: None,
            timeout_secs: None,
            melt_options: None,
            extra_json: None,
            quote_id: cdk::mint::QuoteId::new(),
        }))
    }

    #[tokio::test]
    async fn notes_the_last_refusal_in_scope() {
        let p = public(Refuser);
        let unit = CurrencyUnit::Sat;
        let (r, noted) = scope(p.get_payment_quote(&unit, outgoing())).await;
        assert!(r.is_err());
        assert_eq!(noted, Some(Error::Custom("rigs down".into()).to_string()));
        let (_, noted) = scope(p.make_payment(&unit, outgoing())).await;
        assert_eq!(noted, Some(Error::Custom("no payouts".into()).to_string()));
        let opts = IncomingPaymentOptions::Custom(Box::new(
            cdk::cdk_payment::CustomIncomingPaymentOptions {
                method: "usdt".into(),
                description: None,
                amount: None,
                unix_expiry: None,
                extra_json: None,
                quote_id: cdk::mint::QuoteId::new(),
                pubkey: None,
            },
        ));
        let (_, noted) = scope(p.create_incoming_payment_request(opts)).await;
        assert_eq!(noted, Some(Error::Custom("sold out".into()).to_string()));
        // Reads and the event stream pass through without noting.
        let (_, noted) = scope(async {
            let _ = p.get_settings().await;
            let _ = p.wait_payment_event().await;
            let _ = p
                .check_outgoing_payment(&PaymentIdentifier::CustomId("x".into()))
                .await;
            p.check_incoming_payment_status(&PaymentIdentifier::CustomId("x".into()))
                .await
                .unwrap()
        })
        .await;
        assert!(noted.is_none());
        assert!(p.is_payment_event_stream_active());
        p.cancel_payment_event_stream();
        p.start().await.unwrap();
        p.stop().await.unwrap();
        // Outside a scope a refusal is simply returned.
        assert!(p.get_payment_quote(&unit, outgoing()).await.is_err());
    }

    #[test]
    fn restores_only_the_hidden_detail() {
        let hidden = br#"{"code":50000,"detail":"Payment backend error"}"#;
        let out = restore(hidden, "rigs down").unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["detail"], "rigs down");
        assert_eq!(v["code"], 50000);
        assert!(restore(br#"{"code":11001,"detail":"Token already spent"}"#, "x").is_none());
        assert!(restore(b"not json", "x").is_none());
        assert!(restore(br#"{"code":1}"#, "x").is_none());
    }
}
