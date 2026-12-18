//! Stitch Express withdrawals: `POST /api/v1/token`, then `POST /api/v1/withdrawal`.
//!
//! A withdrawal carries no idempotency key, reference, identifier or destination: Stitch Express
//! pays the bank account verified on the Express account, and its success reply is a bare
//! `{"success":true}`. Each request is a new withdrawal, and no call can say whether an earlier one
//! happened. So this rail reports an unknown outcome and never retries; the lifecycle parks the
//! cash-out for statement reconciliation.
//!
//! The attempt reference travels in one header for attribution in request logs only. It is not an
//! idempotency key: Stitch Express does not deduplicate on it, and nothing here relies on it.
//!
//! Replies are classified only from shapes recorded against the sandbox. Anything else that is not
//! a server error is an unknown outcome, so an unrecorded refusal parks the amount instead of
//! releasing it.

use async_trait::async_trait;
use reqwest::{Client, StatusCode};
use serde::Serialize;
use serde_json::Value;

use super::http::{self, Reply, TransportFailure};
use super::{SubmitOrder, Submitter};
use crate::config::StitchExpressConfig;
use crate::lifecycle::{AttemptEnd, AttemptOutcome, Refusal};

/// The header carrying the attempt reference, for attribution in request logs only. Its wire name
/// is the one Stitch Express documents for its other routes; a withdrawal is not deduplicated by
/// it, and Cashout never resends a withdrawal on the strength of it.
const ATTEMPT_ATTRIBUTION_HEADER: &str = "idempotency-key";

/// Refusal codes recorded from the sandbox for a withdrawal that was definitely not made. An
/// insufficient-balance refusal was never recorded, so its shape parks until it is.
const RECORDED_REFUSAL_CODES: [&str; 1] = ["amount_above_maximum"];
/// The field whose recorded validation error refuses a withdrawal before it is made.
const RECORDED_REFUSAL_FIELD: &str = "amount";

/// The scope that covers withdrawals.
const TOKEN_SCOPE: &str = "client_paymentrequest";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TokenRequest<'request> {
    client_id: &'request str,
    client_secret: &'request str,
    scope: &'request str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WithdrawalRequest<'request> {
    amount: i64,
    withdrawal_type: &'request str,
}

/// The Stitch Express withdrawal rail.
#[derive(Clone)]
pub struct StitchExpressWithdrawals {
    client: Client,
    config: StitchExpressConfig,
}

impl std::fmt::Debug for StitchExpressWithdrawals {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StitchExpressWithdrawals")
            .field("base_url", &self.config.base_url.as_str())
            .finish()
    }
}

impl StitchExpressWithdrawals {
    /// Builds the rail.
    ///
    /// # Errors
    /// [`reqwest::Error`] when the HTTP client cannot start.
    pub fn new(config: StitchExpressConfig) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: http::client()?,
            config,
        })
    }

    fn url(&self, path: &str) -> reqwest::Url {
        let mut url = self.config.base_url.clone();
        url.set_path(&format!(
            "{}{path}",
            self.config.base_url.path().trim_end_matches('/')
        ));
        url
    }

    /// Exchanges the client secret for a short-lived token; `None` when none was issued. No money
    /// moves here, so any failure is safe to retry.
    async fn token(&self, order: &SubmitOrder) -> Option<String> {
        let timeout = http::remaining(order.deadline)?;
        let request = self
            .client
            .post(self.url("/api/v1/token"))
            .json(&TokenRequest {
                client_id: &self.config.client_id,
                client_secret: &self.config.client_secret,
                scope: TOKEN_SCOPE,
            });
        let reply = http::exchange(request, timeout).await.ok()?;
        if reply.status != StatusCode::OK {
            return None;
        }
        let body = reply.body?;
        let token = body.get("data")?.get("accessToken")?.as_str()?;
        (!token.is_empty()).then(|| token.to_owned())
    }
}

#[async_trait]
impl Submitter for StitchExpressWithdrawals {
    async fn submit(&self, order: &SubmitOrder) -> AttemptOutcome {
        let Some(token) = self.token(order).await else {
            return AttemptOutcome::Refused(Refusal::NothingSent);
        };
        let Some(timeout) = http::remaining(order.deadline) else {
            return AttemptOutcome::Refused(Refusal::NothingSent);
        };
        let request = self
            .client
            .post(self.url("/api/v1/withdrawal"))
            .bearer_auth(token)
            .header(ATTEMPT_ATTRIBUTION_HEADER, &order.reference)
            .json(&WithdrawalRequest {
                amount: order.amount.get(),
                withdrawal_type: &self.config.withdrawal_type,
            });
        match http::exchange(request, timeout).await {
            Ok(reply) => classify_withdrawal(&reply),
            Err(TransportFailure::NotDelivered) => AttemptOutcome::Refused(Refusal::NothingSent),
            Err(TransportFailure::Indeterminate(end)) => AttemptOutcome::Unknown(end),
        }
    }
}

/// Whether `body` is one of the refusal envelopes recorded against the sandbox: `success: false`
/// with a recorded code, or with a field error on the amount.
fn recorded_refusal(body: Option<&Value>) -> bool {
    let Some(body) =
        body.filter(|value| value.get("success").and_then(Value::as_bool) == Some(false))
    else {
        return false;
    };
    let coded = body
        .get("code")
        .and_then(Value::as_str)
        .is_some_and(|code| RECORDED_REFUSAL_CODES.contains(&code));
    let field_error = body
        .get("fieldErrors")
        .and_then(|errors| errors.get(RECORDED_REFUSAL_FIELD))
        .and_then(Value::as_array)
        .is_some_and(|messages| !messages.is_empty());
    coded || field_error
}

/// Classifies a withdrawal reply, from the envelopes recorded against the Stitch Express sandbox.
///
/// Only a recorded `400` refusal releases the amount, and only the recorded plain `401` counts as
/// nothing sent. A rate limit (`429`), a `403` and any other unrecorded client error are unknown:
/// nobody has shown Stitch Express refuses them before making the withdrawal, and an unkeyed
/// withdrawal is never resent on a guess.
#[must_use]
pub fn classify_withdrawal(reply: &Reply) -> AttemptOutcome {
    let body = reply.body.as_ref();
    let success = body
        .and_then(|value| value.get("success"))
        .and_then(Value::as_bool);
    match reply.status {
        StatusCode::OK if success == Some(true) => AttemptOutcome::Confirmed { effect_id: None },
        StatusCode::OK => AttemptOutcome::Unknown(AttemptEnd::InvalidResponse),
        // The bearer token was refused before the withdrawal route ran.
        StatusCode::UNAUTHORIZED => AttemptOutcome::Refused(Refusal::NothingSent),
        StatusCode::BAD_REQUEST if recorded_refusal(body) => {
            AttemptOutcome::Refused(Refusal::Final)
        }
        status if status.is_client_error() => AttemptOutcome::Unknown(AttemptEnd::InvalidResponse),
        _ => AttemptOutcome::Unknown(AttemptEnd::ErrorStatus),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reply(status: u16, body: Option<Value>) -> Reply {
        Reply {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::IM_A_TEAPOT),
            body,
        }
    }

    #[test]
    fn bare_success_is_confirmed_without_an_effect_id() {
        assert_eq!(
            classify_withdrawal(&reply(200, Some(json!({"success": true})))),
            AttemptOutcome::Confirmed { effect_id: None }
        );
    }

    #[test]
    fn coded_refusals_are_final() {
        let body = json!({"success": false, "code": "amount_above_maximum", "generalErrors": ["Withdrawal amount cannot be more than 2147483647 cents"], "fieldErrors": {}});
        assert_eq!(
            classify_withdrawal(&reply(400, Some(body))),
            AttemptOutcome::Refused(Refusal::Final)
        );
        let field =
            json!({"success": false, "generalErrors": [], "fieldErrors": {"amount": ["negative"]}});
        assert_eq!(
            classify_withdrawal(&reply(400, Some(field))),
            AttemptOutcome::Refused(Refusal::Final)
        );
    }

    #[test]
    fn only_the_recorded_401_sent_nothing() {
        assert_eq!(
            classify_withdrawal(&reply(401, None)),
            AttemptOutcome::Refused(Refusal::NothingSent)
        );
    }

    #[test]
    fn rate_limits_and_forbidden_are_unknown_never_resent() {
        for status in [429, 403] {
            assert_eq!(
                classify_withdrawal(&reply(status, None)),
                AttemptOutcome::Unknown(AttemptEnd::InvalidResponse),
                "{status}"
            );
        }
    }

    #[test]
    fn unrecorded_refusal_shapes_do_not_release() {
        let unrecorded_code = json!({"success": false, "code": "withdrawal_limit", "generalErrors": [], "fieldErrors": {}});
        let other_field = json!({"success": false, "generalErrors": [], "fieldErrors": {"withdrawalType": ["invalid"]}});
        let bare = json!({"success": false});
        let never_recorded = json!({"success": false, "code": "insufficient_balance", "generalErrors": ["Insufficient balance"], "fieldErrors": {}});
        for body in [unrecorded_code, other_field, bare, never_recorded] {
            assert_eq!(
                classify_withdrawal(&reply(400, Some(body.clone()))),
                AttemptOutcome::Unknown(AttemptEnd::InvalidResponse),
                "{body}"
            );
        }
        let recorded_on_other_status = json!({"success": false, "code": "amount_above_maximum"});
        assert_eq!(
            classify_withdrawal(&reply(409, Some(recorded_on_other_status))),
            AttemptOutcome::Unknown(AttemptEnd::InvalidResponse)
        );
    }

    #[test]
    fn server_errors_and_odd_replies_are_unknown() {
        assert_eq!(
            classify_withdrawal(&reply(500, None)),
            AttemptOutcome::Unknown(AttemptEnd::ErrorStatus)
        );
        assert_eq!(
            classify_withdrawal(&reply(502, Some(json!({})))),
            AttemptOutcome::Unknown(AttemptEnd::ErrorStatus)
        );
        assert_eq!(
            classify_withdrawal(&reply(200, None)),
            AttemptOutcome::Unknown(AttemptEnd::InvalidResponse)
        );
        assert_eq!(
            classify_withdrawal(&reply(200, Some(json!({"success": false})))),
            AttemptOutcome::Unknown(AttemptEnd::InvalidResponse)
        );
        assert_eq!(
            classify_withdrawal(&reply(404, None)),
            AttemptOutcome::Unknown(AttemptEnd::InvalidResponse)
        );
    }
}
