//! The worker: claims due cash-outs, sends attempts, reconciles unknown keyed outcomes and
//! applies webhooks. Several workers may run at once; row locks and leases keep them apart.

use std::future::Future;

use sea_orm::DatabaseConnection;
use tokio::time::Instant;
use uuid::Uuid;

use crate::cashouts::{self, CashoutError, StatusResult, Terms};
use crate::config::{ExpressPayoutAccount, WorkerDefects, WorkerTimings};
use crate::domain::{CashoutState, Rail};
use crate::entities::cashouts as cashout_rows;
use crate::inbox;
use crate::rails::{ExpectedTransfer, Rails, SubmitOrder};

/// One worker process's dependencies.
#[derive(Debug, Clone)]
pub struct Worker {
    database: DatabaseConnection,
    rails: Rails,
    timings: WorkerTimings,
    defects: WorkerDefects,
    express_payout_account: Option<ExpressPayoutAccount>,
    webhook_secret: String,
    id: Uuid,
}

/// What a worker is built from.
#[derive(Debug, Clone)]
pub struct WorkerParts {
    /// Database.
    pub database: DatabaseConnection,
    /// Provider rails.
    pub rails: Rails,
    /// Bounds.
    pub timings: WorkerTimings,
    /// Seeded defects.
    pub defects: WorkerDefects,
    /// The bank account Stitch Express pays withdrawals into, as configured now.
    pub express_payout_account: Option<ExpressPayoutAccount>,
    /// The secret that signs provider webhooks.
    pub webhook_secret: String,
}

impl Worker {
    /// Builds a worker with a fresh lease identity.
    #[must_use]
    pub fn new(parts: WorkerParts) -> Self {
        Self {
            database: parts.database,
            rails: parts.rails,
            timings: parts.timings,
            defects: parts.defects,
            express_payout_account: parts.express_payout_account,
            webhook_secret: parts.webhook_secret,
            id: Uuid::new_v4(),
        }
    }

    /// Runs until `shutdown` resolves. A job in progress finishes first.
    pub async fn run(&self, shutdown: impl Future<Output = ()>) {
        tokio::pin!(shutdown);
        loop {
            let worked = self.tick().await;
            if worked {
                continue;
            }
            tokio::select! {
                () = &mut shutdown => return,
                () = tokio::time::sleep(self.timings.poll) => {}
            }
        }
    }

    /// Does at most one job and one notification. Returns whether anything was done.
    pub async fn tick(&self) -> bool {
        let job = match cashouts::claim_due(&self.database, self.timings.lease, self.id).await {
            Ok(Some(cashout)) => {
                if let Err(error) = self.process(cashout).await {
                    tracing::error!(%cashout, error = %error, "job failed; it is retried after its lease");
                }
                true
            }
            Ok(None) => false,
            Err(error) => {
                tracing::error!(error = %error, "could not claim a job");
                false
            }
        };
        let notification =
            match inbox::process_next(&self.database, &self.webhook_secret, self.timings).await {
                Ok(taken) => taken,
                Err(error) => {
                    tracing::error!(error = %error, "could not process the inbox");
                    false
                }
            };
        job || notification
    }

    /// Does whatever a claimed cash-out needs now.
    ///
    /// # Errors
    /// [`CashoutError`] when the row is invalid or the database fails.
    pub async fn process(&self, cashout: Uuid) -> Result<(), CashoutError> {
        let row = cashouts::load(&self.database, cashout).await?;
        let terms = Terms::of(&row)?;
        match terms.state {
            CashoutState::Queued => self.attempt(cashout).await,
            CashoutState::Submitting => {
                let decision =
                    cashouts::recover(&self.database, cashout, self.timings, self.defects).await?;
                tracing::warn!(%cashout, ?decision, "recovered an attempt left in flight");
                Ok(())
            }
            CashoutState::OutcomeUnknown | CashoutState::ProviderPending => {
                self.reconcile(&row, terms).await
            }
            CashoutState::Parked
            | CashoutState::ReviewRequired
            | CashoutState::Succeeded
            | CashoutState::Failed
            | CashoutState::Reversed => Ok(cashouts::drop_job(&self.database, cashout).await?),
        }
    }

    /// Whether a queued cash-out's recorded destination is one its rail can still pay. A
    /// withdrawal pays the Express account's verified bank account, so it must still be the one
    /// recorded at creation.
    fn destination_reachable(&self, row: &cashout_rows::Model, rail: Rail) -> bool {
        match rail {
            Rail::PaystackTransfer => true,
            Rail::StitchExpressWithdrawal => {
                self.express_payout_account.as_ref().is_some_and(|account| {
                    account.bank_code.as_str() == row.bank_code
                        && account.account_number.as_str() == row.account_number
                })
            }
        }
    }

    async fn attempt(&self, cashout: Uuid) -> Result<(), CashoutError> {
        let queued = cashouts::load(&self.database, cashout).await?;
        if !self.destination_reachable(&queued, Terms::of(&queued)?.rail) {
            tracing::error!(%cashout, "the configured payout account no longer matches; held for review, nothing sent");
            return cashouts::hold_unreachable(&self.database, cashout).await;
        }
        let Some(row) = cashouts::start_attempt(&self.database, cashout).await? else {
            return Ok(());
        };
        let terms = Terms::of(&row)?;
        let order = SubmitOrder {
            reference: row.attempt_reference.clone(),
            amount: terms.amount,
            currency: terms.currency,
            holder_name: row.holder_name.clone(),
            account_number: row.account_number.clone(),
            bank_code: row.bank_code.clone(),
            deadline: Instant::now() + self.timings.provider_timeout,
        };
        let outcome = self.rails.submitter(terms.rail).submit(&order).await;
        let decision = cashouts::finish_attempt(
            &self.database,
            cashout,
            row.attempts,
            &outcome,
            self.timings,
            self.defects,
        )
        .await?;
        match decision {
            Some(decision) => {
                tracing::info!(%cashout, attempt = row.attempts, ?outcome, ?decision, "attempt ended")
            }
            None => {
                tracing::warn!(%cashout, attempt = row.attempts, ?outcome, "attempt ended after recovery; the reply changed nothing")
            }
        }
        Ok(())
    }

    async fn reconcile(&self, row: &cashout_rows::Model, terms: Terms) -> Result<(), CashoutError> {
        let Some(lookup) = self.rails.lookup(terms.rail) else {
            tracing::error!(cashout = %row.id, "an unkeyed cash-out cannot be reconciled automatically");
            return Ok(cashouts::drop_job(&self.database, row.id).await?);
        };
        let expected = ExpectedTransfer {
            reference: row.attempt_reference.clone(),
            amount: terms.amount,
            currency: terms.currency,
            deadline: Instant::now() + self.timings.provider_timeout,
        };
        let result = match lookup.status(&expected).await {
            Ok(reading) => StatusResult::Read(reading),
            Err(_) => StatusResult::Failed,
        };
        let decision =
            cashouts::record_status(&self.database, row.id, &result, self.timings, self.defects)
                .await?;
        tracing::info!(cashout = %row.id, ?result, ?decision, "status read");
        Ok(())
    }
}
