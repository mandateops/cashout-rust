//! Withdrawals, payouts, their settlement and their read models.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{ApiError, AppState, Body, Caller};
use crate::auth::{Principal, Role};
use crate::cashouts::{
    self as lifecycle_store, Destination, NewCashout, Settlement, StatementFinding,
};
use crate::domain::{ClientReference, Currency, Rail, StatementReference, destination_of};
use crate::entities::{bank_accounts, cashout_events, cashouts, payees};
use crate::ledger::Shortfall;
use crate::money::MinorUnits;

/// The wallet balance name reported in readings.
const WALLET_BALANCE: &str = "wallet";

/// A withdrawal to the caller's own verified bank account.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WithdrawalRequest {
    client_reference: ClientReference,
    bank_account_id: Uuid,
    currency: Currency,
    amount_minor: MinorUnits,
}

/// A payout to one of the caller's payees.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PayoutRequest {
    client_reference: ClientReference,
    payee_id: Uuid,
    currency: Currency,
    amount_minor: MinorUnits,
}

/// An operator's statement finding for a parked withdrawal.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettleRequest {
    finding: StatementFinding,
    statement_reference: StatementReference,
}

/// A cash-out as its owner sees it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CashoutView {
    cashout_id: Uuid,
    client_reference: String,
    rail: String,
    state: String,
    currency: String,
    amount_minor: String,
    provider_reference: String,
    attempts: i32,
    created_at: DateTime<Utc>,
}

impl From<cashouts::Model> for CashoutView {
    fn from(row: cashouts::Model) -> Self {
        Self {
            cashout_id: row.id,
            client_reference: row.client_reference,
            rail: row.rail,
            state: row.state,
            currency: row.currency,
            amount_minor: row.amount_minor.to_string(),
            provider_reference: row.provider_reference,
            attempts: row.attempts,
            created_at: row.created_at,
        }
    }
}

fn validated_amount(rail: Rail, currency: Currency, amount: MinorUnits) -> Result<(), ApiError> {
    if amount.is_zero() {
        return Err(ApiError::Invalid("amountMinor: at least 1".to_owned()));
    }
    if amount > rail.maximum() {
        return Err(ApiError::Invalid(format!(
            "amountMinor: at most {}",
            rail.maximum()
        )));
    }
    if !rail.supports(currency) {
        return Err(ApiError::Invalid(
            "currency: not supported on this rail".to_owned(),
        ));
    }
    Ok(())
}

async fn create(
    state: &AppState,
    principal: &Principal,
    new: NewCashout,
) -> Result<(StatusCode, Json<CashoutView>), ApiError> {
    let shortfall = if state.skip_balance_check {
        Shortfall::DrawnFromClearing
    } else {
        Shortfall::Refused
    };
    let created = lifecycle_store::create(&state.database, &new, shortfall).await?;
    let status = if created.replayed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    tracing::info!(tenant = %principal.tenant, cashout = %created.cashout.id, replayed = created.replayed, "cash-out accepted");
    Ok((status, Json(created.cashout.into())))
}

/// `POST /v1/withdrawals`: reserves the amount and queues an unkeyed withdrawal to the caller's
/// own verified bank account. A Stitch Express withdrawal names no destination: it pays the bank
/// account verified on the Express account. So the caller's account must be that account, or the
/// request is refused before anything is reserved.
pub async fn create_withdrawal(
    State(state): State<AppState>,
    caller: Caller,
    Body(request): Body<WithdrawalRequest>,
) -> Result<(StatusCode, Json<CashoutView>), ApiError> {
    let principal = caller.require(Role::WalletUser)?;
    let rail = Rail::StitchExpressWithdrawal;
    validated_amount(rail, request.currency, request.amount_minor)?;
    let account = bank_accounts::Entity::find_by_id(request.bank_account_id)
        .filter(bank_accounts::Column::TenantId.eq(principal.tenant.as_str()))
        .filter(bank_accounts::Column::Owner.eq(principal.subject.as_str()))
        .one(&state.database)
        .await?
        .ok_or(ApiError::NotFound)?;
    if account.verified_by.is_none() {
        return Err(ApiError::Conflict("bank_account_unverified"));
    }
    let Some(payout_account) = &state.express_payout_account else {
        return Err(ApiError::Forbidden("withdrawals_disabled"));
    };
    let reaches_account = payout_account.bank_code.as_str() == account.bank_code
        && payout_account.account_number.as_str() == account.account_number;
    if !reaches_account {
        return Err(ApiError::Conflict("destination_not_reachable"));
    }
    let new = NewCashout {
        tenant: principal.tenant.clone(),
        owner: principal.subject.clone(),
        initiated_by: principal.subject.clone(),
        client_reference: request.client_reference,
        rail,
        destination: Destination {
            id: account.id,
            holder_name: account.holder_name,
            account_number: account.account_number,
            bank_code: account.bank_code,
        },
        currency: request.currency,
        amount: request.amount_minor,
    };
    create(&state, principal, new).await
}

/// `POST /v1/payouts`: reserves the amount and queues a keyed transfer to one of the caller's
/// payees.
pub async fn create_payout(
    State(state): State<AppState>,
    caller: Caller,
    Body(request): Body<PayoutRequest>,
) -> Result<(StatusCode, Json<CashoutView>), ApiError> {
    let principal = caller.require(Role::WalletUser)?;
    let rail = Rail::PaystackTransfer;
    validated_amount(rail, request.currency, request.amount_minor)?;
    let payee = payees::Entity::find_by_id(request.payee_id)
        .filter(payees::Column::TenantId.eq(principal.tenant.as_str()))
        .filter(payees::Column::Owner.eq(principal.subject.as_str()))
        .one(&state.database)
        .await?
        .ok_or(ApiError::NotFound)?;
    let new = NewCashout {
        tenant: principal.tenant.clone(),
        owner: principal.subject.clone(),
        initiated_by: principal.subject.clone(),
        client_reference: request.client_reference,
        rail,
        destination: Destination {
            id: payee.id,
            holder_name: payee.name,
            account_number: payee.account_number,
            bank_code: payee.bank_code,
        },
        currency: request.currency,
        amount: request.amount_minor,
    };
    create(&state, principal, new).await
}

/// `POST /v1/withdrawals/{id}/settle`: an operator settles a parked withdrawal from the bank
/// statement. Nothing is resent.
pub async fn settle_withdrawal(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Body(request): Body<SettleRequest>,
) -> Result<Json<CashoutView>, ApiError> {
    let principal = caller.require(Role::Operator)?;
    let settlement = Settlement {
        tenant: principal.tenant.clone(),
        cashout: id,
        operator: principal.subject.clone(),
        finding: request.finding,
        statement: request.statement_reference,
    };
    let row = lifecycle_store::settle_parked(&state.database, &settlement).await?;
    Ok(Json(row.into()))
}

/// `GET /v1/cashouts/{id}`: an owner reads their own cash-out; an operator reads any in the tenant.
pub async fn read(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<CashoutView>, ApiError> {
    let principal = caller.require_any(&[Role::WalletUser, Role::Operator])?;
    let row = lifecycle_store::load(&state.database, id)
        .await
        .map_err(ApiError::from)?;
    let visible = row.tenant_id == principal.tenant
        && (principal.has(Role::Operator) || row.owner == principal.subject);
    if !visible {
        return Err(ApiError::NotFound);
    }
    Ok(Json(row.into()))
}

/// The terms a history event says were sent.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventView {
    kind: String,
    attempt: Option<i32>,
    key: Option<String>,
    sent_terms: Option<Value>,
    result: Option<String>,
    ended_by: Option<String>,
    effect_id: Option<String>,
    amount_minor: Option<String>,
    detail: Option<String>,
}

impl From<cashout_events::Model> for EventView {
    fn from(row: cashout_events::Model) -> Self {
        Self {
            kind: row.kind,
            attempt: row.attempt,
            key: row.key,
            sent_terms: row.sent_terms,
            result: row.result,
            ended_by: row.ended_by,
            effect_id: row.effect_id,
            amount_minor: row.amount_minor.map(|amount| amount.to_string()),
            detail: row.detail,
        }
    }
}

/// A cash-out's full history, for auditors.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryView {
    tenant_id: String,
    owner: String,
    initiated_by: String,
    client_reference: String,
    rail: String,
    identity: &'static str,
    account: &'static str,
    destination: String,
    currency: String,
    asset: &'static str,
    network: &'static str,
    amount_minor: String,
    provider_reference: String,
    attempt_reference: String,
    state: String,
    attempts: i32,
    transfer_code: Option<String>,
    complete: bool,
    events: Vec<EventView>,
}

/// One balance in a capacity reading.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapacityView {
    balance: &'static str,
    currency: &'static str,
    asset: &'static str,
    available_minor: String,
    committed_minor: String,
    consumed_minor: String,
}

/// `GET /v1/cashouts/by-reference/{reference}/history`: viewers and operators.
pub async fn history(
    State(state): State<AppState>,
    caller: Caller,
    Path(reference): Path<String>,
) -> Result<Json<HistoryView>, ApiError> {
    let principal = caller.require_any(&[Role::Viewer, Role::Operator])?;
    let found = lifecycle_store::history(&state.database, &principal.tenant, &reference).await?;
    let row = found.cashout;
    let rail: Rail = row.rail.parse()?;
    let currency: Currency = row.currency.parse()?;
    Ok(Json(HistoryView {
        destination: destination_of(&row.bank_code, &row.account_number),
        tenant_id: row.tenant_id,
        owner: row.owner,
        initiated_by: row.initiated_by,
        client_reference: row.client_reference,
        rail: row.rail,
        identity: match rail.identity() {
            crate::domain::Identity::Keyed => "keyed",
            crate::domain::Identity::Unkeyed => "unkeyed",
        },
        account: WALLET_BALANCE,
        currency: row.currency,
        asset: currency.asset(),
        network: "bank",
        amount_minor: row.amount_minor.to_string(),
        provider_reference: row.provider_reference,
        attempt_reference: row.attempt_reference,
        state: row.state,
        attempts: row.attempts,
        transfer_code: row.transfer_code,
        complete: found.complete,
        events: found.events.into_iter().map(EventView::from).collect(),
    }))
}

/// `GET /v1/cashouts/by-reference/{reference}/capacity`: viewers and operators.
pub async fn capacity(
    State(state): State<AppState>,
    caller: Caller,
    Path(reference): Path<String>,
) -> Result<Json<CapacityView>, ApiError> {
    let principal = caller.require_any(&[Role::Viewer, Role::Operator])?;
    let reading = lifecycle_store::capacity(&state.database, &principal.tenant, &reference).await?;
    Ok(Json(CapacityView {
        balance: WALLET_BALANCE,
        currency: reading.currency.code(),
        asset: reading.currency.asset(),
        available_minor: reading.available.to_string(),
        committed_minor: reading.committed.to_string(),
        consumed_minor: reading.consumed.to_string(),
    }))
}
