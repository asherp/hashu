//! Cashu mint integration. Wraps `cdk` to expose the TiH unit and the
//! custom melt method `hashrate`, plus the payment rails that sell TiH
//! (`tether` for USDT).
//! See ARCHITECTURE.md §4.1, §5, §7.

pub mod attestation;
pub mod autorent;
pub mod capacity;
pub mod cbf;
pub mod detail;
pub mod discovery;
pub mod epoch;
pub mod expired_pot;
pub mod hashpool;
pub mod heat;
pub mod inbox;
pub mod lightning;
pub mod lnaddress;
pub mod manifest;
pub mod melt;
pub mod nicehash;
pub mod offers;
pub mod onchain;
pub mod oracle;
pub mod payment;
pub mod phoenixd;
pub mod planner;
pub mod pool_allowlist;
pub mod pricing;
pub mod reliability;
pub mod reserve;
pub mod stock;
pub mod sweep;
#[cfg(any(test, feature = "testing"))]
#[doc(hidden)]
pub mod testing;
pub mod tether;
pub mod tips;
