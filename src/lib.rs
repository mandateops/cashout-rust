//! Cashout: a wallet platform whose users cash out to their own verified bank account through an
//! unkeyed provider (Stitch Express withdrawals) and pay third parties through a keyed one
//! (Paystack transfers).
//!
//! A reference implementation: see `README.md` for what it guarantees and `KNOWN_ISSUES.md` for
//! what it does not.

pub mod api;
pub mod auth;
pub mod cashouts;
pub mod config;
pub mod domain;
pub mod entities;
pub mod inbox;
pub mod ledger;
pub mod lifecycle;
pub mod migration;
pub mod money;
pub mod rails;
pub mod telemetry;
pub mod worker;
