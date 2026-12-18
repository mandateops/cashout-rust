//! Durable webhook inbox. The API stores each notification before acknowledging it; the worker,
//! which holds the provider secret, verifies its signature and applies it. Applying a notification
//! and marking its row done commit together, so a crash between them cannot apply it twice or
//! leave it applied but pending.
//!
//! Replay: Paystack signs the body alone, with no timestamp or nonce, so a captured signed body
//! verifies forever. The inbox drops an exact copy of a stored notification, but a copy captured
//! and resent after its row was pruned is accepted again. That is harmless only because applying a
//! notification is monotonic: a cash-out already in the reported state answers `Duplicate`, and a
//! report that contradicts a terminal state holds the cash-out for review rather than moving money.

use chrono::Utc;
use sea_orm::sea_query::{LockBehavior, LockType, OnConflict};
use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, DatabaseConnection, DbErr, EntityTrait,
    IntoActiveModel, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::cashouts::{self, NotificationApplied, ReportedTransfer};
use crate::config::WorkerTimings;
use crate::entities::webhook_inbox;
use crate::rails::paystack;

/// The provider name stored with Paystack notifications.
pub const PAYSTACK: &str = "paystack";
/// Failures after which a notification is parked for a person.
const MAX_FAILURES: i32 = 5;

/// Inbox row states.
mod status {
    pub const PENDING: &str = "pending";
    pub const APPLIED: &str = "applied";
    pub const OBSERVED: &str = "observed";
    pub const UNMATCHED: &str = "unmatched";
    pub const REJECTED: &str = "rejected";
    pub const PARKED: &str = "parked";
}

/// Stores a notification, deduplicated by provider, signature and body. The signature is part of
/// the digest so a forged copy cannot pre-empt the genuine one. Returns whether it was new.
///
/// # Errors
/// [`DbErr`] when the database fails.
pub async fn store(
    database: &DatabaseConnection,
    provider: &str,
    body: &str,
    signature: &str,
) -> Result<bool, DbErr> {
    let digest = hex::encode(Sha256::digest(
        format!("{provider}\n{signature}\n{body}").as_bytes(),
    ));
    let inserted = webhook_inbox::Entity::insert(webhook_inbox::ActiveModel {
        id: ActiveValue::Set(Uuid::new_v4()),
        digest: ActiveValue::Set(digest),
        provider: ActiveValue::Set(provider.to_owned()),
        body: ActiveValue::Set(body.to_owned()),
        signature: ActiveValue::Set(signature.to_owned()),
        status: ActiveValue::Set(status::PENDING.to_owned()),
        failures: ActiveValue::Set(0),
        received_at: ActiveValue::Set(Utc::now()),
        processed_at: ActiveValue::Set(None),
    })
    .on_conflict(
        OnConflict::column(webhook_inbox::Column::Digest)
            .do_nothing()
            .to_owned(),
    )
    .exec_without_returning(database)
    .await?;
    Ok(inserted > 0)
}

/// Verifies and applies the oldest pending notification, if any, in one transaction with its row's
/// new status. A notification that fails to apply leaves no partial effect: its changes roll back
/// to a savepoint and only its failure count moves. Returns whether one was taken.
///
/// # Errors
/// [`DbErr`] when the database fails.
pub async fn process_next(
    database: &DatabaseConnection,
    secret: &str,
    timings: WorkerTimings,
) -> Result<bool, DbErr> {
    let transaction = database.begin().await?;
    let row = webhook_inbox::Entity::find()
        .filter(webhook_inbox::Column::Status.eq(status::PENDING))
        .order_by_asc(webhook_inbox::Column::ReceivedAt)
        .lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
        .one(&transaction)
        .await?;
    let Some(row) = row else {
        transaction.commit().await?;
        return Ok(false);
    };
    let verdict = if row.provider != PAYSTACK
        || !paystack::signature_valid(secret, row.body.as_bytes(), &row.signature)
    {
        Ok(status::REJECTED)
    } else if let Some(parsed) = paystack::parse_notification(&row.body) {
        let reported = ReportedTransfer {
            reference: parsed.reference,
            amount: parsed.amount,
            currency: parsed.currency,
            notification: parsed.notification,
        };
        let savepoint = transaction.begin().await?;
        match cashouts::apply_notification(&savepoint, &reported, timings).await {
            Ok(applied) => {
                savepoint.commit().await?;
                Ok(match applied {
                    NotificationApplied::Applied => status::APPLIED,
                    NotificationApplied::Observed => status::OBSERVED,
                    NotificationApplied::Unmatched => status::UNMATCHED,
                })
            }
            Err(error) => {
                savepoint.rollback().await?;
                Err(error)
            }
        }
    } else {
        Ok(status::UNMATCHED)
    };
    let mut active = row.clone().into_active_model();
    match verdict {
        Ok(outcome) => {
            active.status = ActiveValue::Set(outcome.to_owned());
            active.processed_at = ActiveValue::Set(Some(Utc::now()));
        }
        Err(error) => {
            tracing::warn!(error = %error, "notification could not be applied");
            let failures = row.failures.saturating_add(1);
            active.failures = ActiveValue::Set(failures);
            if failures >= MAX_FAILURES {
                active.status = ActiveValue::Set(status::PARKED.to_owned());
            }
        }
    }
    active.update(&transaction).await?;
    transaction.commit().await?;
    Ok(true)
}
