//! The API's error type and its mapping to HTTP. Clients get a stable code, never internals.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::auth::AuthError;
use crate::cashouts::CashoutError;
use crate::domain::InvalidValue;

/// A refused or failed request.
#[derive(Debug)]
pub enum ApiError {
    /// No valid credential.
    Unauthorised,
    /// The credential lacks the role, or the feature is disabled.
    Forbidden(&'static str),
    /// Nothing by that identifier in the caller's scope.
    NotFound,
    /// The body or a value in it was refused.
    Invalid(String),
    /// The request conflicts with existing state.
    Conflict(&'static str),
    /// The database or another dependency failed; details are logged, not returned.
    Internal(String),
}

#[derive(Serialize)]
struct ErrorBody<'body> {
    error: &'body str,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<&'body str>,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code, detail) = match &self {
            Self::Unauthorised => (StatusCode::UNAUTHORIZED, "unauthorised", None),
            Self::Forbidden(code) => (StatusCode::FORBIDDEN, *code, None),
            Self::NotFound => (StatusCode::NOT_FOUND, "not_found", None),
            Self::Invalid(detail) => (
                StatusCode::BAD_REQUEST,
                "invalid_request",
                Some(detail.as_str()),
            ),
            Self::Conflict(code) => (StatusCode::CONFLICT, *code, None),
            Self::Internal(detail) => {
                tracing::error!(error = %detail, "request failed");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal_error", None)
            }
        };
        (
            status,
            Json(ErrorBody {
                error: code,
                detail,
            }),
        )
            .into_response()
    }
}

impl From<AuthError> for ApiError {
    fn from(_: AuthError) -> Self {
        Self::Unauthorised
    }
}

impl From<InvalidValue> for ApiError {
    fn from(error: InvalidValue) -> Self {
        Self::Invalid(error.to_string())
    }
}

impl From<sea_orm::DbErr> for ApiError {
    fn from(error: sea_orm::DbErr) -> Self {
        Self::Internal(error.to_string())
    }
}

impl From<CashoutError> for ApiError {
    fn from(error: CashoutError) -> Self {
        match error {
            CashoutError::NotFound => Self::NotFound,
            CashoutError::ReferenceConflict => Self::Conflict("client_reference_conflict"),
            CashoutError::InsufficientFunds => Self::Conflict("insufficient_funds"),
            CashoutError::WrongState(_) => Self::Conflict("wrong_state"),
            CashoutError::OwnWithdrawal => Self::Forbidden("own_withdrawal"),
            CashoutError::StatementReused => Self::Conflict("statement_reference_reused"),
            CashoutError::Invalid(inner) => Self::from(inner),
            CashoutError::Corrupt(_) | CashoutError::Money(_) | CashoutError::Database(_) => {
                Self::Internal(error.to_string())
            }
        }
    }
}
