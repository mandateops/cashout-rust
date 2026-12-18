//! Provider rails behind behavioural traits. The worker depends on [`Submitter`] and
//! [`StatusLookup`], never on a concrete provider, so the lifecycle rules stay provider-neutral
//! and tests substitute real HTTP stand-ins.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::time::Instant;

use crate::domain::{Currency, Rail};
use crate::lifecycle::{AttemptOutcome, StatusReading};
use crate::money::MinorUnits;

pub mod http;
pub mod paystack;
pub mod stitch_express;

/// One attempt's terms, frozen at creation and read back from the cash-out row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitOrder {
    /// The reference sent to a keyed provider for this attempt; unused by unkeyed rails.
    pub reference: String,
    /// Amount.
    pub amount: MinorUnits,
    /// Currency.
    pub currency: Currency,
    /// Account holder's name.
    pub holder_name: String,
    /// Destination account number.
    pub account_number: String,
    /// Destination bank code.
    pub bank_code: String,
    /// When the whole attempt, preparatory calls included, must have ended.
    pub deadline: Instant,
}

/// Sends one money-moving request and classifies its outcome. Implementations never retry the
/// money-moving call themselves: retries are the lifecycle's decision.
#[async_trait]
pub trait Submitter: Send + Sync {
    /// Runs one attempt. Errors are outcomes: a failure before the money-moving call is
    /// [`crate::lifecycle::Refusal::NothingSent`]; a failure during it is
    /// [`AttemptOutcome::Unknown`].
    async fn submit(&self, order: &SubmitOrder) -> AttemptOutcome;
}

/// The terms a status reading must echo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedTransfer {
    /// The reference to read by.
    pub reference: String,
    /// Amount.
    pub amount: MinorUnits,
    /// Currency.
    pub currency: Currency,
    /// When the read must have ended.
    pub deadline: Instant,
}

/// A status read that produced no usable answer: the provider was unreachable, answered an
/// error, or answered for other terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LookupFailed;

/// Reads a keyed transfer's status by its reference. Unkeyed rails have none.
#[async_trait]
pub trait StatusLookup: Send + Sync {
    /// Reads the transfer.
    ///
    /// # Errors
    /// [`LookupFailed`] when no usable answer was read.
    async fn status(&self, expected: &ExpectedTransfer) -> Result<StatusReading, LookupFailed>;
}

/// The rails a worker sends through.
#[derive(Clone)]
pub struct Rails {
    /// Unkeyed withdrawals to the account holder's own bank account.
    pub withdrawals: Arc<dyn Submitter>,
    /// Keyed transfers to third parties.
    pub transfers: Arc<dyn Submitter>,
    /// Status reads of keyed transfers.
    pub transfer_status: Arc<dyn StatusLookup>,
}

impl std::fmt::Debug for Rails {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Rails").finish_non_exhaustive()
    }
}

impl Rails {
    /// The submitter for `rail`.
    #[must_use]
    pub fn submitter(&self, rail: Rail) -> &dyn Submitter {
        match rail {
            Rail::StitchExpressWithdrawal => self.withdrawals.as_ref(),
            Rail::PaystackTransfer => self.transfers.as_ref(),
        }
    }

    /// The status lookup for `rail`, if the provider offers one.
    #[must_use]
    pub fn lookup(&self, rail: Rail) -> Option<&dyn StatusLookup> {
        match rail {
            Rail::StitchExpressWithdrawal => None,
            Rail::PaystackTransfer => Some(self.transfer_status.as_ref()),
        }
    }
}
