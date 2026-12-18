//! Wallet balance and manual deposits.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use sea_orm::{DatabaseConnection, SqlErr, TransactionTrait};
use serde::{Deserialize, Serialize};

use super::{ApiError, AppState, Body, Caller};
use crate::auth::Role;
use crate::domain::{Currency, DepositReference, Subject};
use crate::ledger::{self, AccountCode, LedgerError, Movement, Posted};
use crate::money::MinorUnits;

/// A deposit to record.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DepositRequest {
    owner: Subject,
    currency: Currency,
    amount_minor: MinorUnits,
    reference: DepositReference,
}

/// A recorded deposit.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DepositView {
    reference: DepositReference,
    owner: Subject,
    amount_minor: MinorUnits,
    replayed: bool,
}

/// A wallet's spendable balance.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalletView {
    owner: String,
    currency: Currency,
    available_minor: i64,
}

/// `POST /v1/deposits`: an operator records money received for someone else's wallet. Off unless
/// `CASHOUT_MANUAL_DEPOSITS=true`; a reference is recorded once per tenant, and the same reference
/// again, even concurrently, answers as a replay when its terms match.
pub async fn deposit(
    State(state): State<AppState>,
    caller: Caller,
    Body(request): Body<DepositRequest>,
) -> Result<(StatusCode, Json<DepositView>), ApiError> {
    let principal = caller.require(Role::Operator)?;
    if !state.manual_deposits {
        return Err(ApiError::Forbidden("manual_deposits_disabled"));
    }
    if request.amount_minor.is_zero() {
        return Err(ApiError::Invalid("amountMinor: at least 1".to_owned()));
    }
    if request.owner.as_str() == principal.subject {
        return Err(ApiError::Forbidden("own_wallet"));
    }
    let movement = Movement::deposit(
        &principal.tenant,
        request.owner.as_str(),
        request.reference.as_str(),
        request.currency,
        request.amount_minor,
    );
    let posted = match post_once(&state.database, &movement).await {
        // A concurrent deposit under the same reference won the unique key; read it back.
        Err(LedgerError::Database(error))
            if matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) =>
        {
            post_once(&state.database, &movement).await
        }
        other => other,
    }
    .map_err(|error| match error {
        LedgerError::Database(inner) => ApiError::from(inner),
        LedgerError::KeyConflict => ApiError::Conflict("deposit_reference_conflict"),
        other => ApiError::Internal(other.to_string()),
    })?;
    let replayed = posted == Posted::AlreadyPosted;
    let status = if replayed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((
        status,
        Json(DepositView {
            reference: request.reference,
            owner: request.owner,
            amount_minor: request.amount_minor,
            replayed,
        }),
    ))
}

async fn post_once(
    database: &DatabaseConnection,
    movement: &Movement,
) -> Result<Posted, LedgerError> {
    let transaction = database.begin().await?;
    let posted = ledger::post(&transaction, movement).await?;
    transaction.commit().await?;
    Ok(posted)
}

/// `GET /v1/wallet`: the caller's spendable balance.
pub async fn read(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<WalletView>, ApiError> {
    let principal = caller.require(Role::WalletUser)?;
    let currency = Currency::Zar;
    let available = ledger::balance(
        &state.database,
        &principal.tenant,
        &AccountCode::Wallet(principal.subject.clone()),
        currency,
    )
    .await?;
    Ok(Json(WalletView {
        owner: principal.subject.clone(),
        currency,
        available_minor: available,
    }))
}
