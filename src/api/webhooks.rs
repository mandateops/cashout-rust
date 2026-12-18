//! Provider webhooks. The API holds no provider secret: it stores each notification durably and
//! acknowledges it; the worker verifies the signature before anything is applied.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};

use super::{ApiError, AppState};
use crate::inbox;
use crate::rails::paystack::SIGNATURE_HEADER;

/// The largest webhook body stored.
const WEBHOOK_LIMIT_BYTES: usize = 64 * 1024;
/// A hex HMAC-SHA512 signature is exactly this long.
const SIGNATURE_LENGTH: usize = 128;

/// `POST /v1/webhooks/paystack`: stores the notification before acknowledging it.
pub async fn paystack(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let signature = headers
        .get(SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| {
            value.len() == SIGNATURE_LENGTH && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .ok_or(ApiError::Unauthorised)?;
    if body.len() > WEBHOOK_LIMIT_BYTES {
        return Err(ApiError::Invalid("body too large".to_owned()));
    }
    let text = std::str::from_utf8(&body)
        .map_err(|_| ApiError::Invalid("body is not UTF-8".to_owned()))?;
    inbox::store(&state.database, inbox::PAYSTACK, text, signature).await?;
    Ok(StatusCode::OK)
}
