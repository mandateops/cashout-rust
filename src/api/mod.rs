//! HTTP transport: routing, authentication, body limits. Handlers validate input into domain
//! types and delegate to the owning modules.

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Request};
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::routing::{get, post};
use axum::{Json, Router};
use sea_orm::DatabaseConnection;
use serde::de::DeserializeOwned;

use crate::auth::{Authenticator, Principal, Role};
use crate::config::ExpressPayoutAccount;

mod accounts;
mod cashouts;
pub mod error;
mod health;
mod wallet;
mod webhooks;

pub use error::ApiError;

/// The largest request body accepted.
const BODY_LIMIT_BYTES: usize = 64 * 1024;

/// What every handler can reach.
#[derive(Debug, Clone)]
pub struct AppState {
    /// Database.
    pub database: DatabaseConnection,
    /// Token verification.
    pub authenticator: Authenticator,
    /// Whether operators may record deposits.
    pub manual_deposits: bool,
    /// The bank account Stitch Express pays withdrawals into; withdrawals are refused without it.
    pub express_payout_account: Option<ExpressPayoutAccount>,
    /// The seeded skip-balance defect.
    pub skip_balance_check: bool,
}

/// The authenticated caller of a request.
#[derive(Debug, Clone)]
pub struct Caller(pub Principal);

impl Caller {
    /// The principal, if it holds `role`.
    ///
    /// # Errors
    /// [`ApiError::Forbidden`] otherwise.
    pub fn require(&self, role: Role) -> Result<&Principal, ApiError> {
        if self.0.has(role) {
            Ok(&self.0)
        } else {
            Err(ApiError::Forbidden("forbidden"))
        }
    }

    /// The principal, if it holds any of `roles`.
    ///
    /// # Errors
    /// [`ApiError::Forbidden`] otherwise.
    pub fn require_any(&self, roles: &[Role]) -> Result<&Principal, ApiError> {
        if roles.iter().any(|role| self.0.has(*role)) {
            Ok(&self.0)
        } else {
            Err(ApiError::Forbidden("forbidden"))
        }
    }
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let header = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok());
        Ok(Self(state.authenticator.authenticate(header)?))
    }
}

/// A JSON body whose refusal is reported in the API's own error shape. The parser's own message
/// is logged, never returned: it can echo the body and names internal types.
#[derive(Debug)]
pub struct Body<T>(pub T);

impl<T: DeserializeOwned + Send> FromRequest<AppState> for Body<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &AppState) -> Result<Self, Self::Rejection> {
        Json::<T>::from_request(request, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(|rejection: JsonRejection| {
                tracing::debug!(rejection = %rejection.body_text(), "request body refused");
                ApiError::Invalid(rejection_summary(&rejection).to_owned())
            })
    }
}

/// A fixed description of why a body was refused.
fn rejection_summary(rejection: &JsonRejection) -> &'static str {
    match rejection {
        JsonRejection::MissingJsonContentType(_) => "content-type: expected application/json",
        JsonRejection::JsonSyntaxError(_) => "body: not valid JSON",
        JsonRejection::JsonDataError(_) => "body: fields missing, unknown or out of range",
        JsonRejection::BytesRejection(_) => "body: unreadable or too large",
        _ => "body: refused",
    }
}

/// Builds the router.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health/live", get(health::live))
        .route("/health/ready", get(health::ready))
        .route("/v1/bank-accounts", post(accounts::create_bank_account))
        .route(
            "/v1/bank-accounts/{id}/verify",
            post(accounts::verify_bank_account),
        )
        .route("/v1/payees", post(accounts::create_payee))
        .route("/v1/deposits", post(wallet::deposit))
        .route("/v1/wallet", get(wallet::read))
        .route("/v1/withdrawals", post(cashouts::create_withdrawal))
        .route(
            "/v1/withdrawals/{id}/settle",
            post(cashouts::settle_withdrawal),
        )
        .route("/v1/payouts", post(cashouts::create_payout))
        .route("/v1/cashouts/{id}", get(cashouts::read))
        .route(
            "/v1/cashouts/by-reference/{reference}/history",
            get(cashouts::history),
        )
        .route(
            "/v1/cashouts/by-reference/{reference}/capacity",
            get(cashouts::capacity),
        )
        .route("/v1/webhooks/paystack", post(webhooks::paystack))
        .layer(DefaultBodyLimit::max(BODY_LIMIT_BYTES))
        .with_state(state)
}
