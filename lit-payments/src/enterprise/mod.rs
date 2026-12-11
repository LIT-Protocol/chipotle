//! Enterprise committed-use billing: prepaid allotment, recurring add-on fees,
//! and arrears overage across a split payer/invoice Stripe-customer pair.
//!
//! Entry point is [`billing::spawn`], wired in `main.rs`.

pub mod billing;
pub mod calc;
pub mod db;
pub mod email;
pub mod period;
pub mod types;

pub use billing::spawn;
