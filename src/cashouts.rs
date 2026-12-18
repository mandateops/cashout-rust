//! Cash-out lifecycle owner: every state change, its history event, its ledger movement and its
//! outbox job happen here, under the cash-out row lock, in one database transaction.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Alias, Expr, LockBehavior, LockType, OnConflict, Query};
use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, DatabaseConnection,
    DatabaseTransaction, DbErr, EntityTrait, ExprTrait, IntoActiveModel, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, SqlErr, TransactionTrait,
};
use serde_json::json;
use thiserror::Error;
use uuid::Uuid;

use crate::config::{WorkerDefects, WorkerTimings};
use crate::domain::{
    CashoutState, ClientReference, Currency, Identity, InvalidValue, Rail, StatementReference,
    destination_of,
};
use crate::entities::{cashout_events, cashouts, outbox_jobs};
use crate::ledger::{
    self, AccountCode, CashoutFunds, LedgerError, Movement, MovementKind, Shortfall,
};
use crate::lifecycle::{
    self, AttemptContext, AttemptOutcome, Decision, LateReplyContext, Money, Notification,
    NotificationDecision, StatusContext, StatusReading,
};
use crate::money::{MinorUnits, MoneyError};

/// The most events one history reading returns; more are reported as incomplete.
pub const HISTORY_LIMIT: u64 = 200;

/// Why a cash-out operation was refused.
#[derive(Debug, Error)]
pub enum CashoutError {
    /// No such cash-out in the caller's scope.
    #[error("not found")]
    NotFound,
    /// The client reference already names a cash-out with other terms.
    #[error("client reference reused with other terms")]
    ReferenceConflict,
    /// The wallet does not cover the amount.
    #[error("insufficient funds")]
    InsufficientFunds,
    /// The cash-out is not in a state that allows the operation.
    #[error("not allowed in state {0}")]
    WrongState(CashoutState),
    /// An operator tried to settle a withdrawal they own or asked for.
    #[error("an operator cannot settle their own withdrawal")]
    OwnWithdrawal,
    /// The statement reference already proves another paid withdrawal in the tenant.
    #[error("statement reference already cited")]
    StatementReused,
    /// A request value was refused.
    #[error(transparent)]
    Invalid(#[from] InvalidValue),
    /// A stored row could not be read back into domain types.
    #[error("stored row is invalid: {0}")]
    Corrupt(&'static str),
    /// Arithmetic left the supported range.
    #[error(transparent)]
    Money(#[from] MoneyError),
    /// The database failed.
    #[error(transparent)]
    Database(#[from] DbErr),
}

impl From<LedgerError> for CashoutError {
    fn from(error: LedgerError) -> Self {
        match error {
            LedgerError::InsufficientFunds => Self::InsufficientFunds,
            LedgerError::KeyConflict => Self::Corrupt("ledger post key reused"),
            LedgerError::Money(inner) => Self::Money(inner),
            LedgerError::Database(inner) => Self::Database(inner),
        }
    }
}

/// Where a cash-out pays, copied from a verified bank account or a payee at creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    /// The bank account or payee row.
    pub id: Uuid,
    /// Account holder.
    pub holder_name: String,
    /// Account number.
    pub account_number: String,
    /// Bank code.
    pub bank_code: String,
}

/// A request to cash out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCashout {
    /// Tenant.
    pub tenant: String,
    /// Wallet owner.
    pub owner: String,
    /// Who asked.
    pub initiated_by: String,
    /// The caller's idempotency reference.
    pub client_reference: ClientReference,
    /// Rail.
    pub rail: Rail,
    /// Destination.
    pub destination: Destination,
    /// Currency.
    pub currency: Currency,
    /// Amount; at least one minor unit.
    pub amount: MinorUnits,
}

/// A created or replayed cash-out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Created {
    /// The row.
    pub cashout: cashouts::Model,
    /// Whether the client reference already named this exact cash-out.
    pub replayed: bool,
}

/// An event to append.
#[derive(Debug, Clone, Default)]
struct EventRecord {
    kind: &'static str,
    attempt: Option<i32>,
    key: Option<String>,
    sent_terms: Option<serde_json::Value>,
    result: Option<&'static str>,
    ended_by: Option<&'static str>,
    effect_id: Option<String>,
    amount_minor: Option<i64>,
    detail: Option<String>,
}

async fn append_event<Connection: ConnectionTrait>(
    connection: &Connection,
    cashout: Uuid,
    record: EventRecord,
) -> Result<(), DbErr> {
    cashout_events::Entity::insert(cashout_events::ActiveModel {
        id: ActiveValue::NotSet,
        cashout_id: ActiveValue::Set(cashout),
        kind: ActiveValue::Set(record.kind.to_owned()),
        attempt: ActiveValue::Set(record.attempt),
        key: ActiveValue::Set(record.key),
        sent_terms: ActiveValue::Set(record.sent_terms),
        result: ActiveValue::Set(record.result.map(str::to_owned)),
        ended_by: ActiveValue::Set(record.ended_by.map(str::to_owned)),
        effect_id: ActiveValue::Set(record.effect_id),
        amount_minor: ActiveValue::Set(record.amount_minor),
        detail: ActiveValue::Set(record.detail),
        created_at: ActiveValue::Set(Utc::now()),
    })
    .exec_without_returning(connection)
    .await?;
    Ok(())
}

async fn schedule<Connection: ConnectionTrait>(
    connection: &Connection,
    cashout: Uuid,
    due_at: DateTime<Utc>,
) -> Result<(), DbErr> {
    outbox_jobs::Entity::insert(outbox_jobs::ActiveModel {
        cashout_id: ActiveValue::Set(cashout),
        due_at: ActiveValue::Set(due_at),
        lease_until: ActiveValue::Set(None),
        lease_owner: ActiveValue::Set(None),
    })
    .on_conflict(
        OnConflict::column(outbox_jobs::Column::CashoutId)
            .update_columns([
                outbox_jobs::Column::DueAt,
                outbox_jobs::Column::LeaseUntil,
                outbox_jobs::Column::LeaseOwner,
            ])
            .to_owned(),
    )
    .exec_without_returning(connection)
    .await?;
    Ok(())
}

async fn unschedule<Connection: ConnectionTrait>(
    connection: &Connection,
    cashout: Uuid,
) -> Result<(), DbErr> {
    outbox_jobs::Entity::delete_by_id(cashout)
        .exec(connection)
        .await?;
    Ok(())
}

/// `delay` after `now`, saturating at the latest representable instant.
fn after(now: DateTime<Utc>, delay: Duration) -> DateTime<Utc> {
    chrono::Duration::from_std(delay)
        .ok()
        .and_then(|span| now.checked_add_signed(span))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// The database's clock: every deadline and lease is measured against it, so workers whose own
/// clocks drift still agree on when a job is due.
async fn database_now<Connection: ConnectionTrait>(
    connection: &Connection,
) -> Result<DateTime<Utc>, DbErr> {
    const NOW: &str = "now";
    let statement = Query::select()
        .expr_as(Expr::current_timestamp(), Alias::new(NOW))
        .to_owned();
    let row = connection
        .query_one(&statement)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound(NOW.to_owned()))?;
    row.try_get::<DateTime<Utc>>("", NOW)
}

/// `delay` after the database's clock.
async fn due_after<Connection: ConnectionTrait>(
    connection: &Connection,
    delay: Duration,
) -> Result<DateTime<Utc>, DbErr> {
    Ok(after(database_now(connection).await?, delay))
}

fn new_reference(rail: Rail) -> String {
    format!("{}-{}", rail.reference_prefix(), Uuid::new_v4().simple())
}

/// Typed view of a stored cash-out row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Terms {
    /// Rail.
    pub rail: Rail,
    /// State.
    pub state: CashoutState,
    /// Currency.
    pub currency: Currency,
    /// Amount.
    pub amount: MinorUnits,
    /// Attempts so far.
    pub attempts: u32,
}

impl Terms {
    /// Reads the typed terms of `row`.
    ///
    /// # Errors
    /// [`CashoutError::Corrupt`] when a stored value is outside its domain.
    pub fn of(row: &cashouts::Model) -> Result<Self, CashoutError> {
        Ok(Self {
            rail: row
                .rail
                .parse()
                .map_err(|_| CashoutError::Corrupt("rail"))?,
            state: row
                .state
                .parse()
                .map_err(|_| CashoutError::Corrupt("state"))?,
            currency: row
                .currency
                .parse()
                .map_err(|_| CashoutError::Corrupt("currency"))?,
            amount: MinorUnits::try_new(row.amount_minor)
                .map_err(|_| CashoutError::Corrupt("amount"))?,
            attempts: u32::try_from(row.attempts).map_err(|_| CashoutError::Corrupt("attempts"))?,
        })
    }
}

fn funds(row: &cashouts::Model, terms: Terms) -> CashoutFunds {
    CashoutFunds {
        tenant: row.tenant_id.clone(),
        owner: row.owner.clone(),
        cashout: row.id,
        currency: terms.currency,
        amount: terms.amount,
    }
}

fn same_terms(row: &cashouts::Model, new: &NewCashout) -> bool {
    row.rail == new.rail.as_str()
        && row.destination_id == new.destination.id
        && row.currency == new.currency.code()
        && row.amount_minor == new.amount.get()
}

async fn find_by_client_reference<Connection: ConnectionTrait>(
    connection: &Connection,
    new: &NewCashout,
) -> Result<Option<cashouts::Model>, DbErr> {
    cashouts::Entity::find()
        .filter(cashouts::Column::TenantId.eq(new.tenant.as_str()))
        .filter(cashouts::Column::Owner.eq(new.owner.as_str()))
        .filter(cashouts::Column::ClientReference.eq(new.client_reference.as_str()))
        .one(connection)
        .await
}

fn replay(existing: cashouts::Model, new: &NewCashout) -> Result<Created, CashoutError> {
    if same_terms(&existing, new) {
        Ok(Created {
            cashout: existing,
            replayed: true,
        })
    } else {
        Err(CashoutError::ReferenceConflict)
    }
}

/// Creates a cash-out: reserves the amount from the wallet, records the reservation and queues
/// the submission, all in one transaction. The same client reference with the same terms returns
/// the existing cash-out; with other terms it is refused.
///
/// # Errors
/// [`CashoutError::ReferenceConflict`], [`CashoutError::InsufficientFunds`], or a database error.
pub async fn create(
    database: &DatabaseConnection,
    new: &NewCashout,
    shortfall: Shortfall,
) -> Result<Created, CashoutError> {
    if let Some(existing) = find_by_client_reference(database, new).await? {
        return replay(existing, new);
    }
    match insert_reserved(database, new, shortfall).await {
        Ok(cashout) => Ok(Created {
            cashout,
            replayed: false,
        }),
        // A concurrent request with the same client reference won the unique index.
        Err(CashoutError::Database(error))
            if matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) =>
        {
            let existing = find_by_client_reference(database, new)
                .await?
                .ok_or(CashoutError::Database(error))?;
            replay(existing, new)
        }
        Err(error) => Err(error),
    }
}

async fn insert_reserved(
    database: &DatabaseConnection,
    new: &NewCashout,
    shortfall: Shortfall,
) -> Result<cashouts::Model, CashoutError> {
    let transaction = database.begin().await?;
    // Serialises every reservation from this wallet.
    ledger::lock_balance(
        &transaction,
        &new.tenant,
        &AccountCode::Wallet(new.owner.clone()),
        new.currency,
    )
    .await?;
    let now = Utc::now();
    let due = database_now(&transaction).await?;
    let reference = new_reference(new.rail);
    let row = cashouts::ActiveModel {
        id: ActiveValue::Set(Uuid::new_v4()),
        tenant_id: ActiveValue::Set(new.tenant.clone()),
        owner: ActiveValue::Set(new.owner.clone()),
        initiated_by: ActiveValue::Set(new.initiated_by.clone()),
        client_reference: ActiveValue::Set(new.client_reference.as_str().to_owned()),
        rail: ActiveValue::Set(new.rail.as_str().to_owned()),
        destination_id: ActiveValue::Set(new.destination.id),
        holder_name: ActiveValue::Set(new.destination.holder_name.clone()),
        account_number: ActiveValue::Set(new.destination.account_number.clone()),
        bank_code: ActiveValue::Set(new.destination.bank_code.clone()),
        currency: ActiveValue::Set(new.currency.code().to_owned()),
        amount_minor: ActiveValue::Set(new.amount.get()),
        provider_reference: ActiveValue::Set(reference.clone()),
        attempt_reference: ActiveValue::Set(reference),
        state: ActiveValue::Set(CashoutState::Queued.as_str().to_owned()),
        attempts: ActiveValue::Set(0),
        failed_checks: ActiveValue::Set(0),
        not_found_reads: ActiveValue::Set(0),
        ever_unknown: ActiveValue::Set(false),
        transfer_code: ActiveValue::Set(None),
        statement_reference: ActiveValue::Set(None),
        settled_by: ActiveValue::Set(None),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
    }
    .insert(&transaction)
    .await?;
    let terms = Terms::of(&row)?;
    ledger::post(
        &transaction,
        &Movement::for_cashout(&funds(&row, terms), MovementKind::Reserve, shortfall),
    )
    .await?;
    append_event(
        &transaction,
        row.id,
        EventRecord {
            kind: "reserved",
            amount_minor: Some(row.amount_minor),
            ..EventRecord::default()
        },
    )
    .await?;
    schedule(&transaction, row.id, due).await?;
    transaction.commit().await?;
    Ok(row)
}

/// Claims the next due job: one whose lease is free or expired. The claim is committed before
/// any provider call, so a crashed worker's job becomes claimable once its lease expires.
///
/// # Errors
/// [`DbErr`] when the database fails.
pub async fn claim_due(
    database: &DatabaseConnection,
    lease: Duration,
    owner: Uuid,
) -> Result<Option<Uuid>, DbErr> {
    let transaction = database.begin().await?;
    let now = database_now(&transaction).await?;
    let job = outbox_jobs::Entity::find()
        .filter(outbox_jobs::Column::DueAt.lte(now))
        .filter(
            outbox_jobs::Column::LeaseUntil
                .is_null()
                .or(outbox_jobs::Column::LeaseUntil.lt(now)),
        )
        .order_by_asc(outbox_jobs::Column::DueAt)
        .lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
        .one(&transaction)
        .await?;
    let Some(job) = job else {
        transaction.commit().await?;
        return Ok(None);
    };
    let cashout = job.cashout_id;
    let mut claimed = job.into_active_model();
    claimed.lease_until = ActiveValue::Set(Some(after(now, lease)));
    claimed.lease_owner = ActiveValue::Set(Some(owner));
    claimed.update(&transaction).await?;
    transaction.commit().await?;
    Ok(Some(cashout))
}

async fn locked(
    transaction: &DatabaseTransaction,
    cashout: Uuid,
) -> Result<cashouts::Model, CashoutError> {
    cashouts::Entity::find_by_id(cashout)
        .lock_exclusive()
        .one(transaction)
        .await?
        .ok_or(CashoutError::NotFound)
}

/// Reads a cash-out without locking.
///
/// # Errors
/// [`CashoutError::NotFound`] or a database error.
pub async fn load(
    database: &DatabaseConnection,
    cashout: Uuid,
) -> Result<cashouts::Model, CashoutError> {
    cashouts::Entity::find_by_id(cashout)
        .one(database)
        .await?
        .ok_or(CashoutError::NotFound)
}

/// Releases a claimed job whose cash-out needs no automation, deleting it.
///
/// # Errors
/// [`DbErr`] when the database fails.
pub async fn drop_job(database: &DatabaseConnection, cashout: Uuid) -> Result<(), DbErr> {
    unschedule(database, cashout).await
}

fn sent_terms(row: &cashouts::Model, identity: Identity) -> serde_json::Value {
    // A keyed request names its payment by the attempt reference. An unkeyed request names none;
    // the payment it makes is the caller's own reference. An unkeyed withdrawal names no
    // destination either: it pays the Express account's verified bank account, which creation
    // checked is the one recorded here.
    let payment = match identity {
        Identity::Keyed => row.attempt_reference.as_str(),
        Identity::Unkeyed => row.client_reference.as_str(),
    };
    json!({
        "payment": payment,
        "destination": destination_of(&row.bank_code, &row.account_number),
        "amountMinor": row.amount_minor.to_string(),
        "currency": row.currency,
    })
}

/// Holds a queued cash-out for review without sending it, because the account its rail would pay
/// is no longer the one recorded at creation. The amount stays reserved; nothing was sent, so an
/// operator may settle it as not paid.
///
/// # Errors
/// [`CashoutError`] when the row is invalid or the database fails.
pub async fn hold_unreachable(
    database: &DatabaseConnection,
    cashout: Uuid,
) -> Result<(), CashoutError> {
    let transaction = database.begin().await?;
    let row = locked(&transaction, cashout).await?;
    if Terms::of(&row)?.state != CashoutState::Queued {
        transaction.commit().await?;
        return Ok(());
    }
    append_event(
        &transaction,
        row.id,
        EventRecord {
            kind: "destination_unreachable",
            attempt: Some(row.attempts),
            detail: Some("the configured payout account changed since creation".to_owned()),
            ..EventRecord::default()
        },
    )
    .await?;
    unschedule(&transaction, row.id).await?;
    transition(&transaction, &row, CashoutState::ReviewRequired, None).await?;
    transaction.commit().await?;
    Ok(())
}

/// Records the start of an attempt and moves the cash-out to `submitting`, committed before the
/// provider is called. Returns `None` when the cash-out is not queued.
///
/// # Errors
/// [`CashoutError`] when the row is invalid or the database fails.
pub async fn start_attempt(
    database: &DatabaseConnection,
    cashout: Uuid,
) -> Result<Option<cashouts::Model>, CashoutError> {
    let transaction = database.begin().await?;
    let row = locked(&transaction, cashout).await?;
    let terms = Terms::of(&row)?;
    if terms.state != CashoutState::Queued {
        transaction.commit().await?;
        return Ok(None);
    }
    let attempt = row.attempts.checked_add(1).ok_or(MoneyError::Overflow)?;
    let identity = terms.rail.identity();
    // Only a keyed request carries a key; an unkeyed one is recorded without one.
    let key = (identity == Identity::Keyed).then(|| row.attempt_reference.clone());
    append_event(
        &transaction,
        row.id,
        EventRecord {
            kind: "submitted",
            attempt: Some(attempt),
            key,
            sent_terms: Some(sent_terms(&row, identity)),
            ..EventRecord::default()
        },
    )
    .await?;
    let mut active = row.into_active_model();
    active.attempts = ActiveValue::Set(attempt);
    active.state = ActiveValue::Set(CashoutState::Submitting.as_str().to_owned());
    active.updated_at = ActiveValue::Set(Utc::now());
    let updated = active.update(&transaction).await?;
    transaction.commit().await?;
    Ok(Some(updated))
}

/// How one attempt ended, as its `outcome` event records it.
fn outcome_record(attempt: i32, outcome: &AttemptOutcome) -> EventRecord {
    let (result, ended_by, effect_id) = match outcome {
        AttemptOutcome::Confirmed { effect_id } => (
            "confirmed",
            lifecycle::AttemptEnd::Response,
            effect_id.clone(),
        ),
        AttemptOutcome::Pending { effect_id } => (
            "unknown",
            lifecycle::AttemptEnd::Response,
            effect_id.clone(),
        ),
        AttemptOutcome::Refused(_) => ("rejected", lifecycle::AttemptEnd::Response, None),
        AttemptOutcome::Unknown(end) => ("unknown", *end, None),
    };
    EventRecord {
        kind: "outcome",
        attempt: Some(attempt),
        result: Some(result),
        ended_by: Some(ended_by.as_str()),
        effect_id,
        ..EventRecord::default()
    }
}

/// The effect identifier a definite outcome names.
fn effect_of(outcome: &AttemptOutcome) -> Option<String> {
    match outcome {
        AttemptOutcome::Confirmed { effect_id } | AttemptOutcome::Pending { effect_id } => {
            effect_id.clone()
        }
        AttemptOutcome::Refused(_) | AttemptOutcome::Unknown(_) => None,
    }
}

/// Whether an attempt before `attempt` ended unknown or was recovered.
async fn unknown_before(
    transaction: &DatabaseTransaction,
    cashout: Uuid,
    attempt: i32,
) -> Result<bool, DbErr> {
    let earlier = cashout_events::Entity::find()
        .filter(cashout_events::Column::CashoutId.eq(cashout))
        .filter(cashout_events::Column::Attempt.lt(attempt))
        .filter(
            cashout_events::Column::Kind
                .eq("recovered")
                .or(cashout_events::Column::Result.eq("unknown")),
        )
        .count(transaction)
        .await?;
    Ok(earlier > 0)
}

/// Applies a reply for an attempt another worker already recovered, when the lifecycle finds it
/// consistent with the recovery's hold.
async fn finish_late(
    transaction: &DatabaseTransaction,
    row: &cashouts::Model,
    terms: Terms,
    outcome: &AttemptOutcome,
    timings: WorkerTimings,
) -> Result<Option<Decision>, CashoutError> {
    let context = LateReplyContext {
        state: terms.state,
        identity: terms.rail.identity(),
        earlier_unknown: unknown_before(transaction, row.id, row.attempts).await?,
    };
    let Some(decision) = lifecycle::after_late_reply(context, outcome) else {
        return Ok(None);
    };
    let effect_id = effect_of(outcome);
    append_event(transaction, row.id, outcome_record(row.attempts, outcome)).await?;
    if lifecycle::late_reply_contradicts(terms.state, outcome) {
        append_event(
            transaction,
            row.id,
            EventRecord {
                kind: "contradiction",
                attempt: Some(row.attempts),
                detail: Some(format!(
                    "reply {outcome:?} after settling as {}",
                    terms.state
                )),
                ..EventRecord::default()
            },
        )
        .await?;
    }
    let mut active = row.clone().into_active_model();
    if effect_id.is_some() {
        active.transfer_code = ActiveValue::Set(effect_id.clone());
    }
    apply(
        transaction,
        row,
        active,
        Applied {
            decision,
            effect_id,
            timings,
        },
    )
    .await?;
    Ok(Some(decision))
}

/// Records how attempt `attempt` ended and applies the lifecycle's decision.
///
/// A reply for an attempt another worker already recovered is still evidence: when it is definite
/// and consistent with the hold the recovery made (no later attempt, nothing settled since), it is
/// recorded and applied. Any other reply for a superseded attempt changes nothing.
///
/// # Errors
/// [`CashoutError`] when the row is invalid or the database fails.
pub async fn finish_attempt(
    database: &DatabaseConnection,
    cashout: Uuid,
    attempt: i32,
    outcome: &AttemptOutcome,
    timings: WorkerTimings,
    defects: WorkerDefects,
) -> Result<Option<Decision>, CashoutError> {
    let transaction = database.begin().await?;
    let row = locked(&transaction, cashout).await?;
    let terms = Terms::of(&row)?;
    if row.attempts != attempt {
        transaction.commit().await?;
        return Ok(None);
    }
    if terms.state != CashoutState::Submitting {
        let decision = finish_late(&transaction, &row, terms, outcome, timings).await?;
        transaction.commit().await?;
        return Ok(decision);
    }
    let effect_id = effect_of(outcome);
    append_event(&transaction, row.id, outcome_record(attempt, outcome)).await?;
    let context = AttemptContext {
        identity: terms.rail.identity(),
        attempts: terms.attempts,
        max_attempts: timings.max_attempts,
        ever_unknown: row.ever_unknown,
        defects,
    };
    let decision = lifecycle::after_attempt(context, outcome);
    let mut active = row.clone().into_active_model();
    if matches!(outcome, AttemptOutcome::Unknown(_)) {
        active.ever_unknown = ActiveValue::Set(true);
    }
    if effect_id.is_some() {
        active.transfer_code = ActiveValue::Set(effect_id.clone());
    }
    apply(
        &transaction,
        &row,
        active,
        Applied {
            decision,
            effect_id,
            timings,
        },
    )
    .await?;
    transaction.commit().await?;
    Ok(Some(decision))
}

/// Records an attempt found in flight after its lease expired, as an unknown outcome.
///
/// # Errors
/// [`CashoutError`] when the row is invalid or the database fails.
pub async fn recover(
    database: &DatabaseConnection,
    cashout: Uuid,
    timings: WorkerTimings,
    defects: WorkerDefects,
) -> Result<Option<Decision>, CashoutError> {
    let transaction = database.begin().await?;
    let row = locked(&transaction, cashout).await?;
    let terms = Terms::of(&row)?;
    if terms.state != CashoutState::Submitting {
        transaction.commit().await?;
        return Ok(None);
    }
    append_event(
        &transaction,
        row.id,
        EventRecord {
            kind: "recovered",
            attempt: Some(row.attempts),
            ..EventRecord::default()
        },
    )
    .await?;
    let context = AttemptContext {
        identity: terms.rail.identity(),
        attempts: terms.attempts,
        max_attempts: timings.max_attempts,
        ever_unknown: true,
        defects,
    };
    let decision = lifecycle::after_recovery(context);
    let mut active = row.clone().into_active_model();
    active.ever_unknown = ActiveValue::Set(true);
    apply(
        &transaction,
        &row,
        active,
        Applied {
            decision,
            effect_id: None,
            timings,
        },
    )
    .await?;
    transaction.commit().await?;
    Ok(Some(decision))
}

/// What a status read produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusResult {
    /// A usable reading.
    Read(StatusReading),
    /// No usable answer.
    Failed,
}

/// Applies a keyed status read to an unresolved cash-out.
///
/// # Errors
/// [`CashoutError`] when the row is invalid or the database fails.
pub async fn record_status(
    database: &DatabaseConnection,
    cashout: Uuid,
    result: &StatusResult,
    timings: WorkerTimings,
    defects: WorkerDefects,
) -> Result<Option<Decision>, CashoutError> {
    let transaction = database.begin().await?;
    let row = locked(&transaction, cashout).await?;
    let terms = Terms::of(&row)?;
    if !matches!(
        terms.state,
        CashoutState::OutcomeUnknown | CashoutState::ProviderPending
    ) {
        transaction.commit().await?;
        return Ok(None);
    }
    let mut active = row.clone().into_active_model();
    let reading = match result {
        StatusResult::Failed => {
            let failed_checks = row
                .failed_checks
                .checked_add(1)
                .ok_or(MoneyError::Overflow)?;
            active.failed_checks = ActiveValue::Set(failed_checks);
            let exhausted = u32::try_from(failed_checks).unwrap_or(u32::MAX) >= timings.max_checks;
            let decision = Decision::Hold {
                state: if exhausted {
                    CashoutState::ReviewRequired
                } else {
                    terms.state
                },
                recheck: !exhausted,
            };
            apply(
                &transaction,
                &row,
                active,
                Applied {
                    decision,
                    effect_id: None,
                    timings,
                },
            )
            .await?;
            transaction.commit().await?;
            return Ok(Some(decision));
        }
        StatusResult::Read(reading) => reading,
    };
    let not_found_reads = if matches!(reading, StatusReading::NotFound) {
        row.not_found_reads
            .checked_add(1)
            .ok_or(MoneyError::Overflow)?
    } else {
        0
    };
    active.not_found_reads = ActiveValue::Set(not_found_reads);
    let context = StatusContext {
        state: terms.state,
        attempts: terms.attempts,
        max_attempts: timings.max_attempts,
        not_found_reads: u32::try_from(not_found_reads).unwrap_or(u32::MAX),
        required_not_found_reads: timings.not_found_reads,
        defects,
    };
    let decision = lifecycle::after_status(context, reading);
    let effect_id = match reading {
        StatusReading::Paid { effect_id } => effect_id.clone(),
        _ => None,
    };
    if matches!(decision, Decision::Settle { .. }) {
        append_event(
            &transaction,
            row.id,
            EventRecord {
                kind: "late_outcome",
                attempt: Some(row.attempts),
                effect_id: effect_id.clone(),
                ..EventRecord::default()
            },
        )
        .await?;
    }
    if effect_id.is_some() {
        active.transfer_code = ActiveValue::Set(effect_id.clone());
    }
    apply(
        &transaction,
        &row,
        active,
        Applied {
            decision,
            effect_id,
            timings,
        },
    )
    .await?;
    transaction.commit().await?;
    Ok(Some(decision))
}

/// A decision with what applying it needs.
struct Applied {
    decision: Decision,
    effect_id: Option<String>,
    timings: WorkerTimings,
}

async fn apply(
    transaction: &DatabaseTransaction,
    row: &cashouts::Model,
    mut active: cashouts::ActiveModel,
    applied: Applied,
) -> Result<(), CashoutError> {
    let terms = Terms::of(row)?;
    let state = match applied.decision {
        Decision::Settle { money, state } => {
            settle_money(transaction, row, terms, money, applied.effect_id).await?;
            unschedule(transaction, row.id).await?;
            state
        }
        Decision::Hold { state, recheck } => {
            if recheck {
                let due = due_after(transaction, applied.timings.check_delay).await?;
                schedule(transaction, row.id, due).await?;
            } else {
                unschedule(transaction, row.id).await?;
            }
            state
        }
        Decision::Resend { rotate_reference } => {
            if rotate_reference {
                active.attempt_reference = ActiveValue::Set(new_reference(terms.rail));
            }
            active.not_found_reads = ActiveValue::Set(0);
            let due = due_after(transaction, applied.timings.retry_delay).await?;
            schedule(transaction, row.id, due).await?;
            CashoutState::Queued
        }
    };
    active.state = ActiveValue::Set(state.as_str().to_owned());
    active.updated_at = ActiveValue::Set(Utc::now());
    active.update(transaction).await?;
    Ok(())
}

async fn settle_money(
    transaction: &DatabaseTransaction,
    row: &cashouts::Model,
    terms: Terms,
    money: Money,
    effect_id: Option<String>,
) -> Result<(), CashoutError> {
    let (kind, event) = match money {
        Money::Consume => (MovementKind::Consume, "consumed"),
        Money::Release => (MovementKind::Release, "released"),
    };
    ledger::post(
        transaction,
        &Movement::for_cashout(&funds(row, terms), kind, Shortfall::Refused),
    )
    .await?;
    let effect_id = if money == Money::Consume {
        effect_id
    } else {
        None
    };
    append_event(
        transaction,
        row.id,
        EventRecord {
            kind: event,
            effect_id,
            amount_minor: Some(row.amount_minor),
            ..EventRecord::default()
        },
    )
    .await?;
    Ok(())
}

/// What applying a notification did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationApplied {
    /// It changed the cash-out.
    Applied,
    /// It changed nothing: a duplicate, or an attempt still in flight that settles it itself.
    Observed,
    /// It names no cash-out, or other terms than the one it names.
    Unmatched,
}

/// The terms a notification reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedTransfer {
    /// Reference.
    pub reference: String,
    /// Amount in minor units.
    pub amount: i64,
    /// Currency code.
    pub currency: String,
    /// What it reported.
    pub notification: Notification,
}

/// Applies a verified provider notification inside the caller's transaction, so the inbox can
/// mark it done in the same commit. Attribution goes through the server-generated reference,
/// never through anything else in the payload.
///
/// # Errors
/// [`CashoutError`] when the row is invalid or the database fails.
pub async fn apply_notification(
    transaction: &DatabaseTransaction,
    reported: &ReportedTransfer,
    timings: WorkerTimings,
) -> Result<NotificationApplied, CashoutError> {
    let row = cashouts::Entity::find()
        .filter(
            cashouts::Column::AttemptReference
                .eq(reported.reference.as_str())
                .or(cashouts::Column::ProviderReference.eq(reported.reference.as_str())),
        )
        .lock_exclusive()
        .one(transaction)
        .await?;
    let Some(row) = row.filter(|found| {
        found.amount_minor == reported.amount && found.currency == reported.currency
    }) else {
        return Ok(NotificationApplied::Unmatched);
    };
    let terms = Terms::of(&row)?;
    if terms.rail.identity() != Identity::Keyed {
        return Ok(NotificationApplied::Unmatched);
    }
    let effect_id = match &reported.notification {
        Notification::Paid { effect_id } => effect_id.clone(),
        Notification::Failed | Notification::Reversed => None,
    };
    let outcome = match lifecycle::after_notification(terms.state, &reported.notification) {
        NotificationDecision::ObservedInFlight | NotificationDecision::Duplicate => {
            NotificationApplied::Observed
        }
        NotificationDecision::Apply(decision) => {
            append_event(
                transaction,
                row.id,
                EventRecord {
                    kind: "late_outcome",
                    attempt: Some(row.attempts),
                    effect_id: effect_id.clone(),
                    ..EventRecord::default()
                },
            )
            .await?;
            let mut active = row.clone().into_active_model();
            if effect_id.is_some() {
                active.transfer_code = ActiveValue::Set(effect_id.clone());
            }
            apply(
                transaction,
                &row,
                active,
                Applied {
                    decision,
                    effect_id,
                    timings,
                },
            )
            .await?;
            NotificationApplied::Applied
        }
        NotificationDecision::ReverseConsumed => {
            ledger::post(
                transaction,
                &Movement::for_cashout(
                    &funds(&row, terms),
                    MovementKind::Reverse,
                    Shortfall::Refused,
                ),
            )
            .await?;
            append_event(
                transaction,
                row.id,
                EventRecord {
                    kind: "reversed",
                    amount_minor: Some(row.amount_minor),
                    ..EventRecord::default()
                },
            )
            .await?;
            transition(transaction, &row, CashoutState::Reversed, None).await?;
            NotificationApplied::Applied
        }
        NotificationDecision::Contradiction => {
            append_event(
                transaction,
                row.id,
                EventRecord {
                    kind: "contradiction",
                    detail: Some(format!("{:?}", reported.notification)),
                    ..EventRecord::default()
                },
            )
            .await?;
            transition(transaction, &row, CashoutState::ReviewRequired, None).await?;
            unschedule(transaction, row.id).await?;
            NotificationApplied::Applied
        }
    };
    Ok(outcome)
}

async fn transition(
    transaction: &DatabaseTransaction,
    row: &cashouts::Model,
    state: CashoutState,
    settlement: Option<(&str, &StatementReference)>,
) -> Result<(), DbErr> {
    let mut active = row.clone().into_active_model();
    active.state = ActiveValue::Set(state.as_str().to_owned());
    active.updated_at = ActiveValue::Set(Utc::now());
    if let Some((operator, statement)) = settlement {
        active.settled_by = ActiveValue::Set(Some(operator.to_owned()));
        active.statement_reference = ActiveValue::Set(Some(statement.as_str().to_owned()));
    }
    active.update(transaction).await?;
    Ok(())
}

/// What an operator found on the bank statement for a parked withdrawal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatementFinding {
    /// The withdrawal left the provider balance and reached the bank account.
    Paid,
    /// No such withdrawal left the provider balance.
    NotPaid,
}

/// An operator's settlement of a parked unkeyed withdrawal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settlement {
    /// Tenant.
    pub tenant: String,
    /// Cash-out.
    pub cashout: Uuid,
    /// Operator subject.
    pub operator: String,
    /// What the statement shows.
    pub finding: StatementFinding,
    /// The statement line or balance report cited.
    pub statement: StatementReference,
}

/// Settles a parked (or review-held) unkeyed withdrawal from statement evidence. This is the only
/// path that resolves an unknown unkeyed outcome; nothing resends it.
///
/// The operator must be someone other than the wallet owner and whoever asked for the withdrawal,
/// and a statement reference proves at most one paid withdrawal per tenant; a `not_paid` finding
/// may cite one balance report for several withdrawals.
///
/// # Errors
/// [`CashoutError::NotFound`] outside the tenant, [`CashoutError::OwnWithdrawal`] for the owner or
/// initiator, [`CashoutError::WrongState`] unless parked or held for review on an unkeyed rail,
/// [`CashoutError::StatementReused`] for a statement already cited for a paid withdrawal, or a
/// database error.
pub async fn settle_parked(
    database: &DatabaseConnection,
    settlement: &Settlement,
) -> Result<cashouts::Model, CashoutError> {
    let transaction = database.begin().await?;
    let row = locked(&transaction, settlement.cashout).await?;
    if row.tenant_id != settlement.tenant {
        return Err(CashoutError::NotFound);
    }
    if row.owner == settlement.operator || row.initiated_by == settlement.operator {
        return Err(CashoutError::OwnWithdrawal);
    }
    let terms = Terms::of(&row)?;
    let settleable = terms.rail.identity() == Identity::Unkeyed
        && matches!(
            terms.state,
            CashoutState::Parked | CashoutState::ReviewRequired
        );
    if !settleable {
        return Err(CashoutError::WrongState(terms.state));
    }
    let (money, state) = match settlement.finding {
        StatementFinding::Paid => (Money::Consume, CashoutState::Succeeded),
        StatementFinding::NotPaid => (Money::Release, CashoutState::Failed),
    };
    append_event(
        &transaction,
        row.id,
        EventRecord {
            kind: "late_outcome",
            attempt: Some(row.attempts),
            detail: Some(format!(
                "statement {} by {}",
                settlement.statement, settlement.operator
            )),
            ..EventRecord::default()
        },
    )
    .await?;
    settle_money(&transaction, &row, terms, money, None).await?;
    unschedule(&transaction, row.id).await?;
    transition(
        &transaction,
        &row,
        state,
        Some((&settlement.operator, &settlement.statement)),
    )
    .await
    .map_err(|error| {
        if matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) {
            CashoutError::StatementReused
        } else {
            CashoutError::Database(error)
        }
    })?;
    transaction.commit().await?;
    load(database, settlement.cashout).await
}

/// A cash-out's history, in commit order.
#[derive(Debug, Clone, PartialEq)]
pub struct History {
    /// The row.
    pub cashout: cashouts::Model,
    /// Up to [`HISTORY_LIMIT`] events.
    pub events: Vec<cashout_events::Model>,
    /// Whether every event is included.
    pub complete: bool,
}

/// Reads a cash-out's history in one repeatable-read snapshot.
///
/// # Errors
/// [`CashoutError::NotFound`] or a database error.
pub async fn history(
    database: &DatabaseConnection,
    tenant: &str,
    reference: &str,
) -> Result<History, CashoutError> {
    let transaction = database
        .begin_with_config(
            Some(sea_orm::IsolationLevel::RepeatableRead),
            Some(sea_orm::AccessMode::ReadOnly),
        )
        .await?;
    let cashout = cashouts::Entity::find()
        .filter(cashouts::Column::TenantId.eq(tenant))
        .filter(cashouts::Column::ProviderReference.eq(reference))
        .one(&transaction)
        .await?
        .ok_or(CashoutError::NotFound)?;
    let mut events = cashout_events::Entity::find()
        .filter(cashout_events::Column::CashoutId.eq(cashout.id))
        .order_by_asc(cashout_events::Column::Id)
        .limit(HISTORY_LIMIT + 1)
        .all(&transaction)
        .await?;
    let complete = events.len() as u64 <= HISTORY_LIMIT;
    events.truncate(usize::try_from(HISTORY_LIMIT).unwrap_or(usize::MAX));
    transaction.commit().await?;
    Ok(History {
        cashout,
        events,
        complete,
    })
}

/// One cash-out's amount split into what is free, held and paid, from the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capacity {
    /// Not held and not paid: released, or never reserved.
    pub available: MinorUnits,
    /// Held while the outcome is open.
    pub committed: MinorUnits,
    /// Paid out, counted gross: a later reversal does not undo it.
    pub consumed: MinorUnits,
    /// Currency.
    pub currency: Currency,
}

/// Reads a cash-out's capacity in one repeatable-read snapshot.
///
/// # Errors
/// [`CashoutError::NotFound`], a corrupt row, or a database error.
pub async fn capacity(
    database: &DatabaseConnection,
    tenant: &str,
    reference: &str,
) -> Result<Capacity, CashoutError> {
    let transaction = database
        .begin_with_config(
            Some(sea_orm::IsolationLevel::RepeatableRead),
            Some(sea_orm::AccessMode::ReadOnly),
        )
        .await?;
    let row = cashouts::Entity::find()
        .filter(cashouts::Column::TenantId.eq(tenant))
        .filter(cashouts::Column::ProviderReference.eq(reference))
        .one(&transaction)
        .await?
        .ok_or(CashoutError::NotFound)?;
    let terms = Terms::of(&row)?;
    let committed = MinorUnits::try_new(
        ledger::balance(
            &transaction,
            tenant,
            &AccountCode::Reserve(row.id),
            terms.currency,
        )
        .await?,
    )
    .map_err(|_| CashoutError::Corrupt("reserve balance"))?;
    let consumed = if ledger::posted(&transaction, MovementKind::Consume, row.id).await? {
        terms.amount
    } else {
        MinorUnits::ZERO
    };
    transaction.commit().await?;
    let available = terms.amount.checked_sub(committed)?.checked_sub(consumed)?;
    Ok(Capacity {
        available,
        committed,
        consumed,
        currency: terms.currency,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadlines_saturate_instead_of_overflowing() {
        let now = DateTime::<Utc>::UNIX_EPOCH;
        assert_eq!(after(now, Duration::ZERO), now);
        assert_eq!(
            after(now, Duration::from_millis(1_500)),
            now + chrono::Duration::milliseconds(1_500)
        );
        assert_eq!(after(now, Duration::MAX), DateTime::<Utc>::MAX_UTC);
        assert_eq!(
            after(DateTime::<Utc>::MAX_UTC, Duration::from_secs(1)),
            DateTime::<Utc>::MAX_UTC
        );
    }
}
