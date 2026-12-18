//! Integration harness: a fresh PostgreSQL database per test, the real API on a local port, the
//! real worker, and provider stand-ins over HTTP.

#![allow(dead_code)]

pub mod fakes;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use cashout::api::{self, AppState};
use cashout::auth::Authenticator;
use cashout::config::{
    ExpressPayoutAccount, PaystackConfig, StitchExpressConfig, WorkerDefects, WorkerTimings,
};
use cashout::domain::{AccountNumber, BankCode};
use cashout::entities::{ledger_entries, tenants};
use cashout::migration::Migrator;
use cashout::rails::Rails;
use cashout::rails::paystack::PaystackTransfers;
use cashout::rails::stitch_express::StitchExpressWithdrawals;
use cashout::worker::{Worker, WorkerParts};
use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use jsonwebtoken::{EncodingKey, Header};
use reqwest::StatusCode;
use sea_orm::{ActiveValue, Database, DatabaseConnection, EntityTrait};
use sea_orm_migration::MigratorTrait;
use serde_json::{Value, json};
use sha2::Sha512;
use sqlx::migrate::MigrateDatabase;
use uuid::Uuid;

use fakes::{FakePaystack, FakeStitch};

/// Signs development JWTs in tests only.
pub const JWT_SECRET: &str = "integration-test-secret-0123456789abcdef";
/// The Paystack test key the stand-in accepts; it also signs webhooks.
pub const PAYSTACK_KEY: &str = "paystack-integration-key";
/// The Stitch Express secret the stand-in accepts.
pub const STITCH_SECRET: &str = "stitch-integration-secret";
/// The main tenant.
pub const TENANT: &str = "tenant-a";
/// A second tenant, for isolation tests.
pub const OTHER_TENANT: &str = "tenant-b";
/// The wallet owner most tests use.
pub const OWNER: &str = "user-1";
/// The operator most tests use.
pub const OPERATOR: &str = "operator-1";
/// The owner's bank account: the one verified on the Stitch Express account.
pub const OWN_BANK_CODE: &str = "250655";
/// The owner's account number.
pub const OWN_ACCOUNT_NUMBER: &str = "0123456789";

/// The bank account the Stitch Express stand-in pays withdrawals into.
pub fn express_payout_account() -> ExpressPayoutAccount {
    ExpressPayoutAccount {
        bank_code: BankCode::parse(OWN_BANK_CODE).expect("a valid bank code"),
        account_number: AccountNumber::parse(OWN_ACCOUNT_NUMBER).expect("a valid account number"),
    }
}

/// Short bounds so tests finish quickly; the order matches production's constraints.
pub fn timings() -> WorkerTimings {
    WorkerTimings {
        lease: Duration::from_millis(1_500),
        provider_timeout: Duration::from_millis(600),
        retry_delay: Duration::from_millis(50),
        check_delay: Duration::from_millis(50),
        poll: Duration::from_millis(10),
        max_attempts: 5,
        max_checks: 4,
        not_found_reads: 2,
    }
}

/// One test's world.
pub struct Harness {
    /// Its own database.
    pub database: DatabaseConnection,
    /// The API's base URL.
    pub api: String,
    /// Stitch Express stand-in.
    pub stitch: FakeStitch,
    /// Paystack stand-in.
    pub paystack: FakePaystack,
    /// A worker over the same database and stand-ins.
    pub worker: Worker,
    http: reqwest::Client,
}

/// What a harness starts with.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Worker defects.
    pub defects: WorkerDefects,
    /// The API's skip-balance defect.
    pub skip_balance_check: bool,
    /// The worker's payout account number, when it was reconfigured away from the API's.
    pub worker_payout_account_number: Option<&'static str>,
}

/// A new, migrated database with both tenants.
pub async fn fresh_database() -> DatabaseConnection {
    let admin = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL names a PostgreSQL server, such as postgres://cashout:cashout@localhost:55433/postgres");
    let base = admin
        .rsplit_once('/')
        .map_or(admin.as_str(), |(server, _)| server);
    let url = format!("{base}/cashout_test_{}", Uuid::new_v4().simple());
    sqlx::Postgres::create_database(&url)
        .await
        .expect("the test server allows creating databases");
    let database = Database::connect(&url)
        .await
        .expect("the new database accepts connections");
    Migrator::up(&database, None)
        .await
        .expect("the schema applies to an empty database");
    for tenant in [TENANT, OTHER_TENANT] {
        tenants::Entity::insert(tenants::ActiveModel {
            id: ActiveValue::Set(tenant.to_owned()),
            created_at: ActiveValue::Set(Utc::now()),
        })
        .exec_without_returning(&database)
        .await
        .expect("tenants insert into an empty table");
    }
    database
}

impl Harness {
    /// Starts a harness with no defects.
    pub async fn start() -> Self {
        Self::start_with(Options::default()).await
    }

    /// Starts a harness.
    pub async fn start_with(options: Options) -> Self {
        let database = fresh_database().await;
        let stitch = FakeStitch::start(STITCH_SECRET).await;
        let paystack = FakePaystack::start(PAYSTACK_KEY).await;
        let state = AppState {
            database: database.clone(),
            authenticator: Authenticator::new(Some(JWT_SECRET), None),
            manual_deposits: true,
            express_payout_account: Some(express_payout_account()),
            skip_balance_check: options.skip_balance_check,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free local port is available");
        let api = format!(
            "http://{}",
            listener
                .local_addr()
                .expect("a bound listener has an address")
        );
        tokio::spawn(async move { axum::serve(listener, api::router(state)).await });
        let transfers = Arc::new(
            PaystackTransfers::new(
                PaystackConfig {
                    base_url: paystack.url.parse().expect("a stand-in URL parses"),
                    secret_key: PAYSTACK_KEY.to_owned(),
                },
                "test transfer".to_owned(),
            )
            .expect("the HTTP client starts"),
        );
        let withdrawals = Arc::new(
            StitchExpressWithdrawals::new(StitchExpressConfig {
                base_url: stitch.url.parse().expect("a stand-in URL parses"),
                client_id: "test-client".to_owned(),
                client_secret: STITCH_SECRET.to_owned(),
                withdrawal_type: "DEFAULT".to_owned(),
            })
            .expect("the HTTP client starts"),
        );
        let worker = Worker::new(WorkerParts {
            database: database.clone(),
            rails: Rails {
                withdrawals,
                transfers: transfers.clone(),
                transfer_status: transfers,
            },
            timings: timings(),
            defects: options.defects,
            express_payout_account: Some(options.worker_payout_account_number.map_or_else(
                express_payout_account,
                |number| ExpressPayoutAccount {
                    account_number: AccountNumber::parse(number).expect("a valid account number"),
                    ..express_payout_account()
                },
            )),
            webhook_secret: PAYSTACK_KEY.to_owned(),
        });
        Self {
            database,
            api,
            stitch,
            paystack,
            worker,
            http: reqwest::Client::new(),
        }
    }

    /// Sends a request as `token`; returns status and JSON body.
    pub async fn call(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.api))
            .bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("the local API answers");
        let status = response.status();
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        (status, body)
    }

    /// POST as `token`.
    pub async fn post(&self, token: &str, path: &str, body: Value) -> (StatusCode, Value) {
        self.call(token, reqwest::Method::POST, path, Some(body))
            .await
    }

    /// GET as `token`.
    pub async fn get(&self, token: &str, path: &str) -> (StatusCode, Value) {
        self.call(token, reqwest::Method::GET, path, None).await
    }

    /// Posts a webhook body with `signature`.
    pub async fn webhook(&self, body: &str, signature: &str) -> StatusCode {
        self.http
            .post(format!("{}/v1/webhooks/paystack", self.api))
            .header("x-paystack-signature", signature)
            .header("content-type", "application/json")
            .body(body.to_owned())
            .send()
            .await
            .expect("the local API answers")
            .status()
    }

    /// Credits `owner`'s wallet.
    pub async fn fund(&self, owner: &str, amount: i64) {
        let reference = format!("deposit-{}", Uuid::new_v4().simple());
        let (status, body) = self
            .post(
                &operator(),
                "/v1/deposits",
                json!({"owner": owner, "currency": "ZAR", "amountMinor": amount.to_string(), "reference": reference}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    /// Registers and verifies the owner's bank account; returns its id.
    pub async fn verified_account(&self) -> String {
        let (status, body) = self
            .post(&user(OWNER), "/v1/bank-accounts", json!({"name": "Thandi Nkosi", "accountNumber": OWN_ACCOUNT_NUMBER, "bankCode": OWN_BANK_CODE}))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = text(&body, "bankAccountId");
        let (status, body) = self
            .post(
                &operator(),
                &format!("/v1/bank-accounts/{id}/verify"),
                json!({}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        id
    }

    /// Registers a payee for the owner; returns its id.
    pub async fn payee(&self) -> String {
        let (status, body) = self
            .post(&user(OWNER), "/v1/payees", json!({"name": "Supplier One", "accountNumber": "9876543210", "bankCode": "250655"}))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        text(&body, "payeeId")
    }

    /// Requests a withdrawal.
    pub async fn withdraw(
        &self,
        account: &str,
        reference: &str,
        amount: i64,
    ) -> (StatusCode, Value) {
        self.post(
            &user(OWNER),
            "/v1/withdrawals",
            json!({"clientReference": reference, "bankAccountId": account, "currency": "ZAR", "amountMinor": amount.to_string()}),
        )
        .await
    }

    /// Requests a payout.
    pub async fn pay(&self, payee: &str, reference: &str, amount: i64) -> (StatusCode, Value) {
        self.post(
            &user(OWNER),
            "/v1/payouts",
            json!({"clientReference": reference, "payeeId": payee, "currency": "ZAR", "amountMinor": amount.to_string()}),
        )
        .await
    }

    /// The owner's spendable balance.
    pub async fn balance(&self) -> i64 {
        let (status, body) = self.get(&user(OWNER), "/v1/wallet").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["availableMinor"]
            .as_i64()
            .expect("availableMinor is a number")
    }

    /// The cash-out's history as a viewer reads it.
    pub async fn history(&self, reference: &str) -> Value {
        let (status, body) = self
            .get(
                &viewer(TENANT),
                &format!("/v1/cashouts/by-reference/{reference}/history"),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// The cash-out's capacity as a viewer reads it.
    pub async fn capacity(&self, reference: &str) -> Value {
        let (status, body) = self
            .get(
                &viewer(TENANT),
                &format!("/v1/cashouts/by-reference/{reference}/capacity"),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// Runs the worker until `done` holds, failing after ten seconds.
    pub async fn run_until<Check, Ready>(&self, mut done: Check)
    where
        Check: FnMut() -> Ready,
        Ready: Future<Output = bool>,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !done().await {
            assert!(
                tokio::time::Instant::now() < deadline,
                "condition not reached within ten seconds"
            );
            if !self.worker.tick().await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    /// Runs the worker until the cash-out reaches `state`.
    pub async fn run_until_state(&self, reference: &str, state: &str) {
        self.run_until(|| async { self.history(reference).await["state"] == state })
            .await;
    }

    /// Lets the worker run for `period` regardless of state.
    pub async fn run_for(&self, period: Duration) {
        let deadline = tokio::time::Instant::now() + period;
        while tokio::time::Instant::now() < deadline {
            if !self.worker.tick().await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    /// Asserts every ledger transaction's legs sum to zero.
    pub async fn assert_ledger_balanced(&self) {
        let entries = ledger_entries::Entity::find()
            .all(&self.database)
            .await
            .expect("entries read");
        let mut sums = std::collections::HashMap::<Uuid, i64>::new();
        for entry in entries {
            *sums.entry(entry.transaction_id).or_default() += entry.delta_minor;
        }
        assert!(
            sums.values().all(|sum| *sum == 0),
            "every transaction balances: {sums:?}"
        );
    }
}

/// A string field of a JSON body.
pub fn text(body: &Value, field: &str) -> String {
    body[field]
        .as_str()
        .unwrap_or_else(|| panic!("{field} is a string in {body}"))
        .to_owned()
}

fn token(subject: &str, tenant: &str, roles: &[&str]) -> String {
    let claims = json!({
        "sub": subject, "tenant": tenant, "roles": roles,
        "iss": "cashout", "aud": "cashout-api", "exp": Utc::now().timestamp() + 3600,
    });
    let key = EncodingKey::from_secret(JWT_SECRET.as_bytes())
        .unwrap_or_else(|error| panic!("invalid test JWT secret: {error}"));
    jsonwebtoken::encode(&Header::default(), &claims, &key).expect("claims encode")
}

/// A wallet user in the main tenant.
pub fn user(subject: &str) -> String {
    token(subject, TENANT, &["wallet_user"])
}

/// A wallet user in another tenant.
pub fn user_in(subject: &str, tenant: &str) -> String {
    token(subject, tenant, &["wallet_user"])
}

/// The operator in the main tenant.
pub fn operator() -> String {
    operator_named(OPERATOR)
}

/// An operator in the main tenant with subject `subject`.
pub fn operator_named(subject: &str) -> String {
    token(subject, TENANT, &["operator"])
}

/// A viewer in `tenant`.
pub fn viewer(tenant: &str) -> String {
    token("auditor", tenant, &["viewer"])
}

/// The Paystack signature of `body`.
pub fn sign(body: &str) -> String {
    let mut mac = Hmac::<Sha512>::new_from_slice(PAYSTACK_KEY.as_bytes())
        .expect("HMAC accepts any key length");
    mac.update(body.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}
