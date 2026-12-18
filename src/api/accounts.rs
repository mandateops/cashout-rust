//! Bank accounts (a wallet owner's own, verified by an operator) and payees (third parties).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use chrono::Utc;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{ApiError, AppState, Body, Caller};
use crate::auth::Role;
use crate::domain::{AccountNumber, BankCode, HolderName};
use crate::entities::{bank_accounts, payees};

/// A bank account or payee to register.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountRequest {
    name: HolderName,
    account_number: AccountNumber,
    bank_code: BankCode,
}

/// A registered bank account.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BankAccountView {
    bank_account_id: Uuid,
    verified: bool,
}

/// A registered payee.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PayeeView {
    payee_id: Uuid,
}

/// `POST /v1/bank-accounts`: registers the caller's own bank account, unverified. The same
/// account again returns the existing registration.
pub async fn create_bank_account(
    State(state): State<AppState>,
    caller: Caller,
    Body(request): Body<AccountRequest>,
) -> Result<(StatusCode, Json<BankAccountView>), ApiError> {
    let principal = caller.require(Role::WalletUser)?;
    let inserted = bank_accounts::Entity::insert(bank_accounts::ActiveModel {
        id: ActiveValue::Set(Uuid::new_v4()),
        tenant_id: ActiveValue::Set(principal.tenant.clone()),
        owner: ActiveValue::Set(principal.subject.clone()),
        holder_name: ActiveValue::Set(request.name.as_str().to_owned()),
        account_number: ActiveValue::Set(request.account_number.as_str().to_owned()),
        bank_code: ActiveValue::Set(request.bank_code.as_str().to_owned()),
        verified_by: ActiveValue::Set(None),
        verified_at: ActiveValue::Set(None),
        created_at: ActiveValue::Set(Utc::now()),
    })
    .on_conflict(
        OnConflict::columns([
            bank_accounts::Column::TenantId,
            bank_accounts::Column::Owner,
            bank_accounts::Column::BankCode,
            bank_accounts::Column::AccountNumber,
        ])
        .do_nothing()
        .to_owned(),
    )
    .exec_without_returning(&state.database)
    .await?;
    let row = bank_accounts::Entity::find()
        .filter(bank_accounts::Column::TenantId.eq(principal.tenant.as_str()))
        .filter(bank_accounts::Column::Owner.eq(principal.subject.as_str()))
        .filter(bank_accounts::Column::BankCode.eq(request.bank_code.as_str()))
        .filter(bank_accounts::Column::AccountNumber.eq(request.account_number.as_str()))
        .one(&state.database)
        .await?
        .ok_or(ApiError::NotFound)?;
    let status = if inserted > 0 {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        Json(BankAccountView {
            bank_account_id: row.id,
            verified: row.verified_by.is_some(),
        }),
    ))
}

/// `POST /v1/bank-accounts/{id}/verify`: an operator confirms the account belongs to its owner.
/// An operator cannot verify an account they own.
pub async fn verify_bank_account(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<BankAccountView>, ApiError> {
    let principal = caller.require(Role::Operator)?;
    let row = bank_accounts::Entity::find_by_id(id)
        .filter(bank_accounts::Column::TenantId.eq(principal.tenant.as_str()))
        .one(&state.database)
        .await?
        .ok_or(ApiError::NotFound)?;
    if row.owner == principal.subject {
        return Err(ApiError::Forbidden("own_account"));
    }
    if row.verified_by.is_none() {
        let mut active = row.into_active_model();
        active.verified_by = ActiveValue::Set(Some(principal.subject.clone()));
        active.verified_at = ActiveValue::Set(Some(Utc::now()));
        active.update(&state.database).await?;
    }
    Ok(Json(BankAccountView {
        bank_account_id: id,
        verified: true,
    }))
}

/// `POST /v1/payees`: registers a third party the caller pays. The same account again returns
/// the existing payee.
pub async fn create_payee(
    State(state): State<AppState>,
    caller: Caller,
    Body(request): Body<AccountRequest>,
) -> Result<(StatusCode, Json<PayeeView>), ApiError> {
    let principal = caller.require(Role::WalletUser)?;
    let inserted = payees::Entity::insert(payees::ActiveModel {
        id: ActiveValue::Set(Uuid::new_v4()),
        tenant_id: ActiveValue::Set(principal.tenant.clone()),
        owner: ActiveValue::Set(principal.subject.clone()),
        name: ActiveValue::Set(request.name.as_str().to_owned()),
        account_number: ActiveValue::Set(request.account_number.as_str().to_owned()),
        bank_code: ActiveValue::Set(request.bank_code.as_str().to_owned()),
        created_at: ActiveValue::Set(Utc::now()),
    })
    .on_conflict(
        OnConflict::columns([
            payees::Column::TenantId,
            payees::Column::Owner,
            payees::Column::BankCode,
            payees::Column::AccountNumber,
        ])
        .do_nothing()
        .to_owned(),
    )
    .exec_without_returning(&state.database)
    .await?;
    let row = payees::Entity::find()
        .filter(payees::Column::TenantId.eq(principal.tenant.as_str()))
        .filter(payees::Column::Owner.eq(principal.subject.as_str()))
        .filter(payees::Column::BankCode.eq(request.bank_code.as_str()))
        .filter(payees::Column::AccountNumber.eq(request.account_number.as_str()))
        .one(&state.database)
        .await?
        .ok_or(ApiError::NotFound)?;
    let status = if inserted > 0 {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(PayeeView { payee_id: row.id })))
}
