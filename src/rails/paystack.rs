//! Paystack transfers: `POST /transferrecipient`, then `POST /transfer` with a stable reference,
//! and `GET /transfer/verify/:reference` to reconcile. Webhooks are signed HMAC-SHA512 over the
//! raw body under the secret key, in `x-paystack-signature`.
//!
//! A reply counts only when it echoes the exact reference, amount and currency sent; anything
//! else is an unknown outcome.

use async_trait::async_trait;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::{Client, StatusCode};
use serde::Serialize;
use serde_json::Value;
use sha2::Sha512;

use super::http::{self, Reply, TransportFailure};
use super::{ExpectedTransfer, LookupFailed, StatusLookup, SubmitOrder, Submitter};
use crate::config::PaystackConfig;
use crate::domain::Currency;
use crate::lifecycle::{AttemptEnd, AttemptOutcome, Notification, Refusal, StatusReading};
use crate::money::MinorUnits;

/// Paystack's recipient type for South African bank accounts.
const RECIPIENT_TYPE_BASA: &str = "basa";
/// The refusal code for a reference Paystack already holds under other terms.
const DUPLICATE_REFERENCE: &str = "duplicate_reference";
/// The refusal code for an unknown reference.
const NOT_FOUND: &str = "not_found";
/// The webhook signature header.
pub const SIGNATURE_HEADER: &str = "x-paystack-signature";

#[derive(Serialize)]
struct RecipientRequest<'request> {
    r#type: &'request str,
    name: &'request str,
    account_number: &'request str,
    bank_code: &'request str,
    currency: &'request str,
}

#[derive(Serialize)]
struct TransferRequest<'request> {
    source: &'request str,
    amount: i64,
    currency: &'request str,
    recipient: &'request str,
    reference: &'request str,
    reason: &'request str,
}

/// The Paystack transfer rail.
#[derive(Clone)]
pub struct PaystackTransfers {
    client: Client,
    config: PaystackConfig,
    reason: String,
}

impl std::fmt::Debug for PaystackTransfers {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PaystackTransfers")
            .field("base_url", &self.config.base_url.as_str())
            .finish()
    }
}

impl PaystackTransfers {
    /// Builds the rail; `reason` is the narration sent with every transfer.
    ///
    /// # Errors
    /// [`reqwest::Error`] when the HTTP client cannot start.
    pub fn new(config: PaystackConfig, reason: String) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: http::client()?,
            config,
            reason,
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

    /// Creates the transfer recipient and returns its `RCP_` code. Paystack returns the existing
    /// recipient for the same account; no money moves.
    async fn recipient(&self, order: &SubmitOrder) -> Option<String> {
        let timeout = http::remaining(order.deadline)?;
        let request = self
            .client
            .post(self.url("/transferrecipient"))
            .bearer_auth(&self.config.secret_key)
            .json(&RecipientRequest {
                r#type: RECIPIENT_TYPE_BASA,
                name: &order.holder_name,
                account_number: &order.account_number,
                bank_code: &order.bank_code,
                currency: order.currency.code(),
            });
        let reply = http::exchange(request, timeout).await.ok()?;
        if !reply.status.is_success() {
            return None;
        }
        let body = reply.body?;
        if body.get("status").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        let code = body.get("data")?.get("recipient_code")?.as_str()?;
        code.starts_with("RCP_").then(|| code.to_owned())
    }
}

#[async_trait]
impl Submitter for PaystackTransfers {
    async fn submit(&self, order: &SubmitOrder) -> AttemptOutcome {
        let Some(recipient) = self.recipient(order).await else {
            return AttemptOutcome::Refused(Refusal::NothingSent);
        };
        let Some(timeout) = http::remaining(order.deadline) else {
            return AttemptOutcome::Refused(Refusal::NothingSent);
        };
        let request = self
            .client
            .post(self.url("/transfer"))
            .bearer_auth(&self.config.secret_key)
            .json(&TransferRequest {
                source: "balance",
                amount: order.amount.get(),
                currency: order.currency.code(),
                recipient: &recipient,
                reference: &order.reference,
                reason: &self.reason,
            });
        let expected = Echo {
            reference: &order.reference,
            amount: order.amount,
            currency: order.currency,
        };
        match http::exchange(request, timeout).await {
            Ok(reply) => classify_transfer(&reply, &expected),
            Err(TransportFailure::NotDelivered) => AttemptOutcome::Refused(Refusal::NothingSent),
            Err(TransportFailure::Indeterminate(end)) => AttemptOutcome::Unknown(end),
        }
    }
}

#[async_trait]
impl StatusLookup for PaystackTransfers {
    async fn status(&self, expected: &ExpectedTransfer) -> Result<StatusReading, LookupFailed> {
        let timeout = http::remaining(expected.deadline).ok_or(LookupFailed)?;
        let mut url = self.url("/transfer/verify/");
        url.path_segments_mut()
            .map_err(|_| LookupFailed)?
            .pop_if_empty()
            .push(&expected.reference);
        let request = self.client.get(url).bearer_auth(&self.config.secret_key);
        let reply = http::exchange(request, timeout)
            .await
            .map_err(|_| LookupFailed)?;
        let echo = Echo {
            reference: &expected.reference,
            amount: expected.amount,
            currency: expected.currency,
        };
        classify_verify(&reply, &echo)
    }
}

/// The terms a reply must echo.
#[derive(Debug, Clone, Copy)]
pub struct Echo<'terms> {
    /// Reference sent.
    pub reference: &'terms str,
    /// Amount sent.
    pub amount: MinorUnits,
    /// Currency sent.
    pub currency: Currency,
}

/// A transfer object's status, when it echoes the expected terms.
fn echoed_status<'body>(data: &'body Value, expected: &Echo<'_>) -> Option<&'body str> {
    let echoes = data.get("reference").and_then(Value::as_str) == Some(expected.reference)
        && data.get("amount").and_then(Value::as_i64) == Some(expected.amount.get())
        && data.get("currency").and_then(Value::as_str) == Some(expected.currency.code());
    echoes
        .then(|| data.get("status").and_then(Value::as_str))
        .flatten()
}

fn transfer_code(data: &Value) -> Option<String> {
    data.get("transfer_code")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn refusal_code(body: Option<&Value>) -> Option<&str> {
    body.and_then(|value| value.get("code"))
        .and_then(Value::as_str)
}

/// Classifies a `POST /transfer` reply.
#[must_use]
pub fn classify_transfer(reply: &Reply, expected: &Echo<'_>) -> AttemptOutcome {
    let body = reply.body.as_ref();
    if reply.status.is_success() {
        let Some(data) = body
            .filter(|value| value.get("status").and_then(Value::as_bool) == Some(true))
            .and_then(|value| value.get("data"))
        else {
            return AttemptOutcome::Unknown(AttemptEnd::InvalidResponse);
        };
        let effect_id = transfer_code(data);
        return match echoed_status(data, expected) {
            Some("success") => AttemptOutcome::Confirmed { effect_id },
            Some("pending" | "received" | "otp" | "queued") => {
                AttemptOutcome::Pending { effect_id }
            }
            Some("failed" | "abandoned" | "rejected") => AttemptOutcome::Refused(Refusal::Final),
            _ => AttemptOutcome::Unknown(AttemptEnd::InvalidResponse),
        };
    }
    match reply.status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => {
            AttemptOutcome::Refused(Refusal::NothingSent)
        }
        // Paystack holds a transfer under this reference already: its outcome is unknown here.
        status if status.is_client_error() && refusal_code(body) == Some(DUPLICATE_REFERENCE) => {
            AttemptOutcome::Unknown(AttemptEnd::Response)
        }
        status
            if status.is_client_error()
                && body
                    .and_then(|value| value.get("status"))
                    .and_then(Value::as_bool)
                    == Some(false) =>
        {
            AttemptOutcome::Refused(Refusal::Final)
        }
        status if status.is_client_error() => AttemptOutcome::Unknown(AttemptEnd::InvalidResponse),
        _ => AttemptOutcome::Unknown(AttemptEnd::ErrorStatus),
    }
}

/// Classifies a `GET /transfer/verify/:reference` reply.
///
/// # Errors
/// [`LookupFailed`] for any reply that is neither a transfer echoing the expected terms nor
/// Paystack's not-found refusal.
pub fn classify_verify(reply: &Reply, expected: &Echo<'_>) -> Result<StatusReading, LookupFailed> {
    let body = reply.body.as_ref();
    if reply.status.is_success() {
        let data = body
            .filter(|value| value.get("status").and_then(Value::as_bool) == Some(true))
            .and_then(|value| value.get("data"))
            .ok_or(LookupFailed)?;
        return match echoed_status(data, expected) {
            Some("success") => Ok(StatusReading::Paid {
                effect_id: transfer_code(data),
            }),
            Some("pending" | "received" | "otp" | "queued") => Ok(StatusReading::Pending),
            Some("failed" | "abandoned" | "rejected") => Ok(StatusReading::Failed),
            Some("reversed") => Ok(StatusReading::Reversed),
            _ => Err(LookupFailed),
        };
    }
    let not_found = matches!(
        reply.status,
        StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST
    ) && refusal_code(body) == Some(NOT_FOUND);
    if not_found {
        Ok(StatusReading::NotFound)
    } else {
        Err(LookupFailed)
    }
}

/// Whether `signature` is the hex HMAC-SHA512 of `body` under `secret`, compared in constant
/// time.
#[must_use]
pub fn signature_valid(secret: &str, body: &[u8], signature: &str) -> bool {
    let Ok(expected) = hex::decode(signature) else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha512>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

/// A notification parsed from a verified webhook body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedNotification {
    /// The transfer reference it is about.
    pub reference: String,
    /// The amount it reports.
    pub amount: i64,
    /// The currency it reports.
    pub currency: String,
    /// What it reports.
    pub notification: Notification,
}

/// Parses a `transfer.*` webhook; `None` for any other event or a malformed body.
#[must_use]
pub fn parse_notification(body: &str) -> Option<ParsedNotification> {
    let value: Value = serde_json::from_str(body).ok()?;
    let data = value.get("data")?;
    let notification = match value.get("event")?.as_str()? {
        "transfer.success" => Notification::Paid {
            effect_id: transfer_code(data),
        },
        "transfer.failed" => Notification::Failed,
        "transfer.reversed" => Notification::Reversed,
        _ => return None,
    };
    Some(ParsedNotification {
        reference: data.get("reference")?.as_str()?.to_owned(),
        amount: data.get("amount")?.as_i64()?,
        currency: data.get("currency")?.as_str()?.to_owned(),
        notification,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const REFERENCE: &str = "co-0123456789abcdef";

    fn expected() -> Echo<'static> {
        Echo {
            reference: REFERENCE,
            amount: MinorUnits::constant(2500),
            currency: Currency::Zar,
        }
    }

    fn reply(status: u16, body: Value) -> Reply {
        Reply {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::IM_A_TEAPOT),
            body: Some(body),
        }
    }

    fn transfer(status: &str, amount: i64, reference: &str) -> Value {
        json!({"status": true, "data": {
            "reference": reference, "amount": amount, "currency": "ZAR", "status": status, "transfer_code": "TRF_1"
        }})
    }

    #[test]
    fn success_echoing_terms_is_confirmed() {
        assert_eq!(
            classify_transfer(
                &reply(200, transfer("success", 2500, REFERENCE)),
                &expected()
            ),
            AttemptOutcome::Confirmed {
                effect_id: Some("TRF_1".to_owned())
            }
        );
        assert_eq!(
            classify_transfer(
                &reply(200, transfer("pending", 2500, REFERENCE)),
                &expected()
            ),
            AttemptOutcome::Pending {
                effect_id: Some("TRF_1".to_owned())
            }
        );
    }

    #[test]
    fn mismatched_echo_is_unknown() {
        for body in [
            transfer("success", 2501, REFERENCE),
            transfer("success", 2500, "co-other-reference"),
        ] {
            assert_eq!(
                classify_transfer(&reply(200, body), &expected()),
                AttemptOutcome::Unknown(AttemptEnd::InvalidResponse)
            );
        }
    }

    #[test]
    fn duplicate_reference_is_unknown_and_other_refusals_final() {
        let duplicate = json!({"status": false, "code": "duplicate_reference", "message": "x", "type": "validation_error"});
        assert_eq!(
            classify_transfer(&reply(400, duplicate), &expected()),
            AttemptOutcome::Unknown(AttemptEnd::Response)
        );
        let declined =
            json!({"status": false, "code": "unknown", "message": "x", "type": "api_error"});
        assert_eq!(
            classify_transfer(&reply(400, declined), &expected()),
            AttemptOutcome::Refused(Refusal::Final)
        );
        assert_eq!(
            classify_transfer(&reply(401, json!({})), &expected()),
            AttemptOutcome::Refused(Refusal::NothingSent)
        );
        assert_eq!(
            classify_transfer(&reply(503, json!({})), &expected()),
            AttemptOutcome::Unknown(AttemptEnd::ErrorStatus)
        );
    }

    #[test]
    fn verify_distinguishes_not_found_from_failure_to_read() {
        let not_found = json!({"status": false, "message": "Transfer not found", "code": "not_found", "type": "validation_error"});
        assert_eq!(
            classify_verify(&reply(404, not_found), &expected()),
            Ok(StatusReading::NotFound)
        );
        assert_eq!(
            classify_verify(&reply(500, json!({})), &expected()),
            Err(LookupFailed)
        );
        assert_eq!(
            classify_verify(&reply(200, transfer("success", 1, REFERENCE)), &expected()),
            Err(LookupFailed)
        );
        assert_eq!(
            classify_verify(
                &reply(200, transfer("reversed", 2500, REFERENCE)),
                &expected()
            ),
            Ok(StatusReading::Reversed)
        );
    }

    #[test]
    fn signatures_are_checked_over_the_exact_body() {
        let secret = "sk_test_secret";
        let body = br#"{"event":"transfer.success"}"#;
        let Ok(mut mac) = Hmac::<Sha512>::new_from_slice(secret.as_bytes()) else {
            panic!("HMAC accepts keys of any length");
        };
        mac.update(body);
        let signature = hex::encode(mac.finalize().into_bytes());
        assert!(signature_valid(secret, body, &signature));
        assert!(!signature_valid(
            secret,
            br#"{"event":"transfer.failed"}"#,
            &signature
        ));
        assert!(!signature_valid("sk_test_other", body, &signature));
        assert!(!signature_valid(secret, body, "not-hex"));
    }

    #[test]
    fn only_transfer_events_parse() {
        let body = json!({"event": "transfer.success", "data": {"reference": REFERENCE, "amount": 2500, "currency": "ZAR", "transfer_code": "TRF_9"}});
        let parsed = parse_notification(&body.to_string());
        assert_eq!(
            parsed.map(|value| value.notification),
            Some(Notification::Paid {
                effect_id: Some("TRF_9".to_owned())
            })
        );
        assert_eq!(
            parse_notification(&json!({"event": "charge.success", "data": {}}).to_string()),
            None
        );
        assert_eq!(parse_notification("not json"), None);
    }
}
