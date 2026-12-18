//! HTTP stand-ins for Stitch Express and Paystack, speaking each provider's wire format. They
//! keep the property each test depends on: Stitch Express makes a new withdrawal for every
//! request, and Paystack makes at most one transfer per reference.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};

/// How long a "lost reply" holds its response: longer than any test's provider timeout.
const LOST_REPLY_HOLD: Duration = Duration::from_secs(3);

/// What the next money-moving request does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Pays and answers.
    Pay,
    /// Accepts a keyed transfer as pending.
    Pend,
    /// Refuses definitely with a recorded refusal; nothing paid.
    Refuse,
    /// Refuses with a shape never recorded from the sandbox (insufficient balance); nothing paid.
    RefuseUnrecorded,
    /// Pays, then never answers in time.
    LoseReply,
    /// Pays, then answers 500.
    FailAfterPaying,
    /// Answers 500 without paying.
    FailWithoutPaying,
    /// Answers 401 without paying.
    Unauthorised,
    /// Answers 429 without paying.
    RateLimited,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a free local port is available");
    let address = listener
        .local_addr()
        .expect("a bound listener has an address");
    tokio::spawn(async move { axum::serve(listener, router).await });
    format!("http://{address}")
}

/// Stitch Express withdrawals.
#[derive(Debug, Default)]
pub struct StitchState {
    script: VecDeque<Step>,
    token_refusals: u32,
    withdrawals: Vec<i64>,
    requests: u32,
    secret: String,
}

/// A running Stitch Express stand-in.
#[derive(Debug, Clone)]
pub struct FakeStitch {
    /// Base URL.
    pub url: String,
    state: Arc<Mutex<StitchState>>,
}

impl FakeStitch {
    /// Starts one that accepts `secret`.
    pub async fn start(secret: &str) -> Self {
        let state = Arc::new(Mutex::new(StitchState {
            secret: secret.to_owned(),
            ..StitchState::default()
        }));
        let router = Router::new()
            .route("/api/v1/token", post(stitch_token))
            .route("/api/v1/withdrawal", post(stitch_withdrawal))
            .with_state(state.clone());
        Self {
            url: serve(router).await,
            state,
        }
    }

    /// Queues what the next withdrawals do; after the script, each pays.
    pub fn script(&self, steps: &[Step]) {
        lock(&self.state).script.extend(steps);
    }

    /// Refuses the next `count` token requests.
    pub fn refuse_tokens(&self, count: u32) {
        lock(&self.state).token_refusals = count;
    }

    /// Every withdrawal made, by amount.
    pub fn withdrawals(&self) -> Vec<i64> {
        lock(&self.state).withdrawals.clone()
    }

    /// Withdrawal requests received with a valid token, whether or not they paid.
    pub fn requests(&self) -> u32 {
        lock(&self.state).requests
    }
}

async fn stitch_token(
    State(state): State<Arc<Mutex<StitchState>>>,
    Json(body): Json<Value>,
) -> Response {
    let mut guard = lock(&state);
    let secret_matches =
        body.get("clientSecret").and_then(Value::as_str) == Some(guard.secret.as_str());
    if guard.token_refusals > 0 || !secret_matches {
        guard.token_refusals = guard.token_refusals.saturating_sub(1);
        let refused = json!({"success": false, "code": "invalid_credentials", "generalErrors": ["Invalid credentials"], "fieldErrors": {}});
        return (StatusCode::BAD_REQUEST, Json(refused)).into_response();
    }
    Json(json!({"success": true, "data": {"accessToken": "stitch-token"}})).into_response()
}

async fn stitch_withdrawal(
    State(state): State<Arc<Mutex<StitchState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        != Some("Bearer stitch-token")
    {
        return (StatusCode::UNAUTHORIZED, "Unauthorised").into_response();
    }
    let amount = body
        .get("amount")
        .and_then(Value::as_i64)
        .unwrap_or_default();
    let step = {
        let mut guard = lock(&state);
        guard.requests += 1;
        let step = guard.script.pop_front().unwrap_or(Step::Pay);
        if matches!(step, Step::Pay | Step::LoseReply | Step::FailAfterPaying) {
            guard.withdrawals.push(amount);
        }
        step
    };
    match step {
        Step::Pay | Step::Pend => Json(json!({"success": true})).into_response(),
        Step::LoseReply => {
            tokio::time::sleep(LOST_REPLY_HOLD).await;
            Json(json!({"success": true})).into_response()
        }
        Step::Refuse => {
            let body = json!({"success": false, "code": "amount_above_maximum", "generalErrors": ["Withdrawal amount cannot be more than 2147483647 cents"], "fieldErrors": {}});
            (StatusCode::BAD_REQUEST, Json(body)).into_response()
        }
        Step::RefuseUnrecorded => {
            let body = json!({"success": false, "code": "insufficient_balance", "generalErrors": ["Insufficient balance"], "fieldErrors": {}});
            (StatusCode::BAD_REQUEST, Json(body)).into_response()
        }
        Step::FailAfterPaying | Step::FailWithoutPaying => {
            (StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong").into_response()
        }
        Step::Unauthorised => (StatusCode::UNAUTHORIZED, "Unauthorised").into_response(),
        Step::RateLimited => (StatusCode::TOO_MANY_REQUESTS, "Too many requests").into_response(),
    }
}

/// One Paystack transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transfer {
    /// Reference.
    pub reference: String,
    /// Amount.
    pub amount: i64,
    /// Status.
    pub status: String,
    /// Code.
    pub code: String,
}

/// Paystack transfers.
#[derive(Debug, Default)]
pub struct PaystackState {
    script: VecDeque<Step>,
    transfers: HashMap<String, Transfer>,
    order: Vec<String>,
    requests: Vec<String>,
    secret: String,
}

/// A running Paystack stand-in.
#[derive(Debug, Clone)]
pub struct FakePaystack {
    /// Base URL.
    pub url: String,
    state: Arc<Mutex<PaystackState>>,
}

impl FakePaystack {
    /// Starts one that accepts `secret`.
    pub async fn start(secret: &str) -> Self {
        let state = Arc::new(Mutex::new(PaystackState {
            secret: secret.to_owned(),
            ..PaystackState::default()
        }));
        let router = Router::new()
            .route("/transferrecipient", post(paystack_recipient))
            .route("/transfer", post(paystack_transfer))
            .route("/transfer/verify/{reference}", get(paystack_verify))
            .with_state(state.clone());
        Self {
            url: serve(router).await,
            state,
        }
    }

    /// Queues what the next transfers do; after the script, each pays.
    pub fn script(&self, steps: &[Step]) {
        lock(&self.state).script.extend(steps);
    }

    /// Every transfer made, in order.
    pub fn transfers(&self) -> Vec<Transfer> {
        let guard = lock(&self.state);
        guard
            .order
            .iter()
            .filter_map(|reference| guard.transfers.get(reference).cloned())
            .collect()
    }

    /// Every reference a transfer request carried, repeats included.
    pub fn requested_references(&self) -> Vec<String> {
        lock(&self.state).requests.clone()
    }

    /// Changes a transfer's status, as a later settlement would.
    pub fn set_status(&self, reference: &str, status: &str) {
        if let Some(transfer) = lock(&self.state).transfers.get_mut(reference) {
            status.clone_into(&mut transfer.status);
        }
    }
}

fn authorised(state: &PaystackState, headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        == Some(format!("Bearer {}", state.secret).as_str())
}

fn transfer_body(transfer: &Transfer) -> Value {
    json!({"status": true, "message": "Transfer has been queued", "data": {
        "reference": transfer.reference, "amount": transfer.amount, "currency": "ZAR",
        "source": "balance", "status": transfer.status, "transfer_code": transfer.code
    }})
}

async fn paystack_recipient(
    State(state): State<Arc<Mutex<PaystackState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorised(&lock(&state), &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"status": false, "message": "Invalid key"})),
        )
            .into_response();
    }
    let account = body
        .get("account_number")
        .and_then(Value::as_str)
        .unwrap_or_default();
    (
        StatusCode::CREATED,
        Json(
            json!({"status": true, "message": "Transfer recipient created successfully",
        "data": {"recipient_code": format!("RCP_{account}"), "active": true}}),
        ),
    )
        .into_response()
}

async fn paystack_transfer(
    State(state): State<Arc<Mutex<PaystackState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let reference = body
        .get("reference")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let amount = body
        .get("amount")
        .and_then(Value::as_i64)
        .unwrap_or_default();
    let step = {
        let mut guard = lock(&state);
        if !authorised(&guard, &headers) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"status": false, "message": "Invalid key"})),
            )
                .into_response();
        }
        guard.requests.push(reference.clone());
        if let Some(existing) = guard.transfers.get(&reference).cloned() {
            // One transfer per reference: a retry answers the transfer already made.
            return if existing.amount == amount {
                Json(transfer_body(&existing)).into_response()
            } else {
                let conflict = json!({"status": false, "message": "Duplicate Transaction Reference", "code": "duplicate_reference", "type": "validation_error"});
                (StatusCode::BAD_REQUEST, Json(conflict)).into_response()
            };
        }
        let step = guard.script.pop_front().unwrap_or(Step::Pay);
        let status = match step {
            Step::Pend => Some("pending"),
            Step::Pay | Step::LoseReply | Step::FailAfterPaying => Some("success"),
            Step::Refuse
            | Step::RefuseUnrecorded
            | Step::FailWithoutPaying
            | Step::Unauthorised
            | Step::RateLimited => None,
        };
        if let Some(status) = status {
            let code = format!("TRF_{}", guard.order.len() + 1);
            guard.order.push(reference.clone());
            guard.transfers.insert(
                reference.clone(),
                Transfer {
                    reference: reference.clone(),
                    amount,
                    status: status.to_owned(),
                    code,
                },
            );
        }
        step
    };
    let made = lock(&state).transfers.get(&reference).cloned();
    match (step, made) {
        (Step::Pay | Step::Pend, Some(transfer)) => Json(transfer_body(&transfer)).into_response(),
        (Step::LoseReply, Some(transfer)) => {
            tokio::time::sleep(LOST_REPLY_HOLD).await;
            Json(transfer_body(&transfer)).into_response()
        }
        (Step::Refuse | Step::RefuseUnrecorded, _) => {
            let declined = json!({"status": false, "message": "You cannot initiate third party payouts at this time", "code": "unknown", "type": "api_error"});
            (StatusCode::BAD_REQUEST, Json(declined)).into_response()
        }
        (Step::Unauthorised | Step::RateLimited, _) => {
            (StatusCode::UNAUTHORIZED, Json(json!({"status": false}))).into_response()
        }
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"status": false, "message": "Server error"})),
        )
            .into_response(),
    }
}

async fn paystack_verify(
    State(state): State<Arc<Mutex<PaystackState>>>,
    headers: HeaderMap,
    Path(reference): Path<String>,
) -> Response {
    let guard = lock(&state);
    if !authorised(&guard, &headers) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"status": false}))).into_response();
    }
    match guard.transfers.get(&reference) {
        Some(transfer) => Json(transfer_body(transfer)).into_response(),
        None => {
            let missing = json!({"status": false, "message": "Transfer not found", "code": "not_found", "type": "validation_error"});
            (StatusCode::NOT_FOUND, Json(missing)).into_response()
        }
    }
}
