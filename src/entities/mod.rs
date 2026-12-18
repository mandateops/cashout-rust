//! SeaORM entities, one module per table. The schema itself lives in `crate::migration`.

pub mod bank_accounts;
pub mod cashout_events;
pub mod cashouts;
pub mod ledger_accounts;
pub mod ledger_entries;
pub mod ledger_transactions;
pub mod outbox_jobs;
pub mod payees;
pub mod tenants;
pub mod webhook_inbox;
