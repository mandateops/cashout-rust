//! Process configuration, read once from the environment and validated before anything starts.
//!
//! Secrets have no defaults. Operational bounds have documented defaults (see `RUNBOOK.md`).

use std::collections::HashMap;
use std::env;
use std::net::SocketAddr;
use std::time::Duration;

use thiserror::Error;

use crate::domain::{AccountNumber, BankCode};

/// A configuration the process refuses to start with.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    /// A required variable is unset or empty.
    #[error("{0} is required")]
    Missing(&'static str),
    /// A variable holds a value of the wrong form.
    #[error("{name}: {rule}")]
    Invalid {
        /// The variable.
        name: &'static str,
        /// What it must hold.
        rule: &'static str,
    },
}

/// The environment as a map, so parsing is testable without touching process state.
#[derive(Debug, Clone, Default)]
pub struct Environment(HashMap<String, String>);

impl Environment {
    /// Reads the process environment.
    #[must_use]
    pub fn from_process() -> Self {
        Self(env::vars().collect())
    }

    /// Builds an environment from pairs, for tests.
    #[must_use]
    pub fn from_pairs<'pair>(pairs: impl IntoIterator<Item = (&'pair str, &'pair str)>) -> Self {
        Self(
            pairs
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
        )
    }

    fn optional(&self, name: &str) -> Option<&str> {
        self.0
            .get(name)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    fn required(&self, name: &'static str) -> Result<&str, ConfigError> {
        self.optional(name).ok_or(ConfigError::Missing(name))
    }

    fn flag(&self, name: &'static str) -> Result<bool, ConfigError> {
        match self.optional(name) {
            None | Some("false") => Ok(false),
            Some("true") => Ok(true),
            Some(_) => Err(ConfigError::Invalid {
                name,
                rule: "true or false",
            }),
        }
    }

    fn milliseconds(&self, name: &'static str, default: u64) -> Result<Duration, ConfigError> {
        let value =
            match self.optional(name) {
                None => default,
                Some(text) => text.parse::<u64>().ok().filter(|value| *value > 0).ok_or(
                    ConfigError::Invalid {
                        name,
                        rule: "a positive whole number of milliseconds",
                    },
                )?,
            };
        Ok(Duration::from_millis(value))
    }

    fn count(&self, name: &'static str, default: u32) -> Result<u32, ConfigError> {
        match self.optional(name) {
            None => Ok(default),
            Some(text) => {
                text.parse::<u32>()
                    .ok()
                    .filter(|value| *value > 0)
                    .ok_or(ConfigError::Invalid {
                        name,
                        rule: "a positive whole number",
                    })
            }
        }
    }

    fn secret(&self, name: &'static str, shortest: usize) -> Result<Option<String>, ConfigError> {
        match self.optional(name) {
            None => Ok(None),
            Some(value) if value.len() >= shortest => Ok(Some(value.to_owned())),
            Some(_) => Err(ConfigError::Invalid {
                name,
                rule: "too short to be a secret",
            }),
        }
    }

    fn base_url(&self, name: &'static str) -> Result<reqwest::Url, ConfigError> {
        let text = self.required(name)?;
        let url = reqwest::Url::parse(text).map_err(|_| ConfigError::Invalid {
            name,
            rule: "an absolute http or https URL",
        })?;
        if !matches!(url.scheme(), "http" | "https") || url.cannot_be_a_base() {
            return Err(ConfigError::Invalid {
                name,
                rule: "an absolute http or https URL",
            });
        }
        Ok(url)
    }
}

/// Paystack live secret keys start with this.
const PAYSTACK_LIVE_PREFIX: &str = "sk_live_";
/// Stitch Express test client ids start with this; any other is treated as live.
const STITCH_EXPRESS_TEST_PREFIX: &str = "test-";

/// The shortest static service token accepted.
const SERVICE_TOKEN_MINIMUM: usize = 24;
/// The shortest JWT signing secret accepted.
const JWT_SECRET_MINIMUM: usize = 32;

/// Static bearer tokens for service accounts, all in one tenant.
#[derive(Clone)]
pub struct ServiceTokens {
    /// The tenant every service account acts in.
    pub tenant: String,
    /// Token for the `svc-client` wallet user.
    pub client: Option<String>,
    /// Token for the `svc-operator` operator.
    pub operator: Option<String>,
    /// Token for the `svc-viewer` read-only auditor.
    pub viewer: Option<String>,
}

impl std::fmt::Debug for ServiceTokens {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServiceTokens")
            .field("tenant", &self.tenant)
            .finish_non_exhaustive()
    }
}

/// Which providers may be called with live credentials. Both processes read the same flags, so the
/// API refuses its seeded defect exactly when the worker would refuse its own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LiveAllowance {
    /// `PAYSTACK_ALLOW_LIVE`.
    pub paystack: bool,
    /// `STITCH_EXPRESS_ALLOW_LIVE`.
    pub stitch_express: bool,
}

impl LiveAllowance {
    fn from_environment(environment: &Environment) -> Result<Self, ConfigError> {
        Ok(Self {
            paystack: environment.flag("PAYSTACK_ALLOW_LIVE")?,
            stitch_express: environment.flag("STITCH_EXPRESS_ALLOW_LIVE")?,
        })
    }

    const fn any(self) -> bool {
        self.paystack || self.stitch_express
    }
}

/// Every seeded defect, read and checked in one place. Each is off by default and refused while
/// any live provider key is allowed. They exist so the MandateOps audit can show it fails a broken
/// build; see `TESTING.md`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeededDefects {
    /// The worker's defects.
    pub worker: WorkerDefects,
    /// `CASHOUT_DEFECT_SKIP_BALANCE_CHECK`: fund a reservation the wallet cannot cover.
    pub skip_balance_check: bool,
}

impl SeededDefects {
    /// Reads every defect flag and refuses any of them alongside a live allowance.
    ///
    /// # Errors
    /// [`ConfigError::Invalid`] for a malformed flag, or a defect while a live key is allowed.
    pub fn from_environment(environment: &Environment) -> Result<Self, ConfigError> {
        let defects = Self {
            worker: WorkerDefects {
                retry_unkeyed: environment.flag("CASHOUT_DEFECT_RETRY_UNKEYED")?,
                release_on_unknown: environment.flag("CASHOUT_DEFECT_RELEASE_ON_UNKNOWN")?,
                fresh_key_per_retry: environment.flag("CASHOUT_DEFECT_FRESH_KEY_PER_RETRY")?,
            },
            skip_balance_check: environment.flag("CASHOUT_DEFECT_SKIP_BALANCE_CHECK")?,
        };
        if defects.any() && LiveAllowance::from_environment(environment)?.any() {
            return Err(ConfigError::Invalid {
                name: "CASHOUT_DEFECT_*",
                rule: "seeded defects are refused while a live provider key is allowed",
            });
        }
        Ok(defects)
    }

    const fn any(self) -> bool {
        self.skip_balance_check
            || self.worker.retry_unkeyed
            || self.worker.release_on_unknown
            || self.worker.fresh_key_per_retry
    }
}

/// The bank account a Stitch Express account pays its withdrawals into: the one verified on the
/// Express account. A withdrawal request names no destination, so this is the only account a
/// withdrawal can reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpressPayoutAccount {
    /// `STITCH_EXPRESS_PAYOUT_BANK_CODE`.
    pub bank_code: BankCode,
    /// `STITCH_EXPRESS_PAYOUT_ACCOUNT_NUMBER`.
    pub account_number: AccountNumber,
}

impl ExpressPayoutAccount {
    fn from_environment(environment: &Environment) -> Result<Option<Self>, ConfigError> {
        let bank_code = environment.optional("STITCH_EXPRESS_PAYOUT_BANK_CODE");
        let account_number = environment.optional("STITCH_EXPRESS_PAYOUT_ACCOUNT_NUMBER");
        match (bank_code, account_number) {
            (None, None) => Ok(None),
            (Some(bank_code), Some(account_number)) => Ok(Some(Self {
                bank_code: BankCode::parse(bank_code).map_err(|_| ConfigError::Invalid {
                    name: "STITCH_EXPRESS_PAYOUT_BANK_CODE",
                    rule: "3 to 10 digits",
                })?,
                account_number: AccountNumber::parse(account_number).map_err(|_| {
                    ConfigError::Invalid {
                        name: "STITCH_EXPRESS_PAYOUT_ACCOUNT_NUMBER",
                        rule: "6 to 20 digits",
                    }
                })?,
            })),
            (None, Some(_)) => Err(ConfigError::Missing("STITCH_EXPRESS_PAYOUT_BANK_CODE")),
            (Some(_), None) => Err(ConfigError::Missing("STITCH_EXPRESS_PAYOUT_ACCOUNT_NUMBER")),
        }
    }
}

/// The API process.
#[derive(Clone)]
pub struct ApiConfig {
    /// `DATABASE_URL`.
    pub database_url: String,
    /// `API_LISTEN`, default `0.0.0.0:8080`.
    pub listen: SocketAddr,
    /// `JWT_HS256_SECRET`: enables user JWTs when set.
    pub jwt_secret: Option<String>,
    /// `CASHOUT_SERVICE_TENANT` with `CASHOUT_{CLIENT,OPERATOR,VIEWER}_TOKEN`.
    pub service_tokens: Option<ServiceTokens>,
    /// `CASHOUT_MANUAL_DEPOSITS`: lets an operator record deposits. Off by default.
    pub manual_deposits: bool,
    /// `STITCH_EXPRESS_PAYOUT_*`: withdrawals are refused while unset.
    pub express_payout_account: Option<ExpressPayoutAccount>,
    /// `CASHOUT_DEFECT_SKIP_BALANCE_CHECK`: a seeded defect for audit negative controls.
    pub skip_balance_check: bool,
}

impl std::fmt::Debug for ApiConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ApiConfig")
            .field("listen", &self.listen)
            .field("jwt", &self.jwt_secret.is_some())
            .field("service_tokens", &self.service_tokens)
            .field("manual_deposits", &self.manual_deposits)
            .field("express_payout_account", &self.express_payout_account)
            .field("skip_balance_check", &self.skip_balance_check)
            .finish_non_exhaustive()
    }
}

impl ApiConfig {
    /// Reads and validates the API configuration.
    ///
    /// # Errors
    /// [`ConfigError`] naming the first variable at fault, when no authentication is set up, or
    /// for a seeded defect while a live provider key is allowed.
    pub fn from_environment(environment: &Environment) -> Result<Self, ConfigError> {
        let listen = environment
            .optional("API_LISTEN")
            .unwrap_or("0.0.0.0:8080")
            .parse()
            .map_err(|_| ConfigError::Invalid {
                name: "API_LISTEN",
                rule: "host:port",
            })?;
        let client = environment.secret("CASHOUT_CLIENT_TOKEN", SERVICE_TOKEN_MINIMUM)?;
        let operator = environment.secret("CASHOUT_OPERATOR_TOKEN", SERVICE_TOKEN_MINIMUM)?;
        let viewer = environment.secret("CASHOUT_VIEWER_TOKEN", SERVICE_TOKEN_MINIMUM)?;
        let service_tokens = if client.is_none() && operator.is_none() && viewer.is_none() {
            None
        } else {
            let tenant = environment.required("CASHOUT_SERVICE_TENANT")?.to_owned();
            Some(ServiceTokens {
                tenant,
                client,
                operator,
                viewer,
            })
        };
        let jwt_secret = environment.secret("JWT_HS256_SECRET", JWT_SECRET_MINIMUM)?;
        if jwt_secret.is_none() && service_tokens.is_none() {
            return Err(ConfigError::Missing(
                "JWT_HS256_SECRET or a CASHOUT_*_TOKEN",
            ));
        }
        Ok(Self {
            database_url: environment.required("DATABASE_URL")?.to_owned(),
            listen,
            jwt_secret,
            service_tokens,
            manual_deposits: environment.flag("CASHOUT_MANUAL_DEPOSITS")?,
            express_payout_account: ExpressPayoutAccount::from_environment(environment)?,
            skip_balance_check: SeededDefects::from_environment(environment)?.skip_balance_check,
        })
    }
}

/// Paystack transfer settings.
#[derive(Clone)]
pub struct PaystackConfig {
    /// `PAYSTACK_BASE_URL`.
    pub base_url: reqwest::Url,
    /// `PAYSTACK_SECRET_KEY`; also the webhook signing key.
    pub secret_key: String,
}

/// Stitch Express withdrawal settings.
#[derive(Clone)]
pub struct StitchExpressConfig {
    /// `STITCH_EXPRESS_BASE_URL`.
    pub base_url: reqwest::Url,
    /// `STITCH_EXPRESS_CLIENT_ID`; test clients start with `test-`.
    pub client_id: String,
    /// `STITCH_EXPRESS_CLIENT_SECRET`.
    pub client_secret: String,
    /// `STITCH_EXPRESS_WITHDRAWAL_TYPE`: `DEFAULT` or `INSTANT`.
    pub withdrawal_type: String,
}

/// The worker's seeded defects; read through [`SeededDefects`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkerDefects {
    /// `CASHOUT_DEFECT_RETRY_UNKEYED`: resend an unkeyed withdrawal whose outcome is unknown.
    pub retry_unkeyed: bool,
    /// `CASHOUT_DEFECT_RELEASE_ON_UNKNOWN`: release the reservation when the outcome is unknown.
    pub release_on_unknown: bool,
    /// `CASHOUT_DEFECT_FRESH_KEY_PER_RETRY`: rotate a keyed transfer's reference on every retry.
    pub fresh_key_per_retry: bool,
}

/// Retry, lease and reconciliation bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerTimings {
    /// `LEASE_MS` (30000): how long a claim lasts before another worker may recover it.
    pub lease: Duration,
    /// `PROVIDER_TIMEOUT_MS` (10000): the whole deadline for one provider attempt.
    pub provider_timeout: Duration,
    /// `RETRY_DELAY_MS` (5000): the wait before a safe resend.
    pub retry_delay: Duration,
    /// `CHECK_DELAY_MS` (15000): the wait between status reads of an unresolved transfer.
    pub check_delay: Duration,
    /// `POLL_MS` (1000): how often an idle worker looks for due work.
    pub poll: Duration,
    /// `MAX_ATTEMPTS` (5): sends of one cash-out before review.
    pub max_attempts: u32,
    /// `MAX_CHECKS` (20): failed status reads before review.
    pub max_checks: u32,
    /// `NOT_FOUND_READS` (2): spaced not-found reads required before a keyed resend.
    pub not_found_reads: u32,
}

/// The worker process.
#[derive(Clone)]
pub struct WorkerConfig {
    /// `DATABASE_URL`.
    pub database_url: String,
    /// Paystack settings.
    pub paystack: PaystackConfig,
    /// Stitch Express settings.
    pub stitch_express: StitchExpressConfig,
    /// Bounds.
    pub timings: WorkerTimings,
    /// Seeded defects.
    pub defects: WorkerDefects,
    /// `STITCH_EXPRESS_PAYOUT_*`: checked again before each withdrawal is sent.
    pub express_payout_account: Option<ExpressPayoutAccount>,
}

impl std::fmt::Debug for WorkerConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkerConfig")
            .field("paystack", &self.paystack.base_url.as_str())
            .field("stitch_express", &self.stitch_express.base_url.as_str())
            .field("timings", &self.timings)
            .field("defects", &self.defects)
            .field("express_payout_account", &self.express_payout_account)
            .finish_non_exhaustive()
    }
}

impl WorkerConfig {
    /// Reads and validates the worker configuration.
    ///
    /// # Errors
    /// [`ConfigError`] for a missing or malformed variable, a live key without its allow flag,
    /// a seeded defect alongside a live key, or timings that would let a lease expire during a
    /// live request.
    pub fn from_environment(environment: &Environment) -> Result<Self, ConfigError> {
        let live = LiveAllowance::from_environment(environment)?;
        let secret_key = environment.required("PAYSTACK_SECRET_KEY")?.to_owned();
        if secret_key.starts_with(PAYSTACK_LIVE_PREFIX) && !live.paystack {
            return Err(ConfigError::Invalid {
                name: "PAYSTACK_SECRET_KEY",
                rule: "a live key (sk_live_) needs PAYSTACK_ALLOW_LIVE=true",
            });
        }
        let client_id = environment.required("STITCH_EXPRESS_CLIENT_ID")?.to_owned();
        if !client_id.starts_with(STITCH_EXPRESS_TEST_PREFIX) && !live.stitch_express {
            return Err(ConfigError::Invalid {
                name: "STITCH_EXPRESS_CLIENT_ID",
                rule: "a test client (test-); set STITCH_EXPRESS_ALLOW_LIVE=true to use any other",
            });
        }
        let withdrawal_type = environment
            .optional("STITCH_EXPRESS_WITHDRAWAL_TYPE")
            .unwrap_or("DEFAULT");
        if !matches!(withdrawal_type, "DEFAULT" | "INSTANT") {
            return Err(ConfigError::Invalid {
                name: "STITCH_EXPRESS_WITHDRAWAL_TYPE",
                rule: "DEFAULT or INSTANT",
            });
        }
        let defects = SeededDefects::from_environment(environment)?.worker;
        let timings = WorkerTimings {
            lease: environment.milliseconds("LEASE_MS", 30_000)?,
            provider_timeout: environment.milliseconds("PROVIDER_TIMEOUT_MS", 10_000)?,
            retry_delay: environment.milliseconds("RETRY_DELAY_MS", 5_000)?,
            check_delay: environment.milliseconds("CHECK_DELAY_MS", 15_000)?,
            poll: environment.milliseconds("POLL_MS", 1_000)?,
            max_attempts: environment.count("MAX_ATTEMPTS", 5)?,
            max_checks: environment.count("MAX_CHECKS", 20)?,
            not_found_reads: environment.count("NOT_FOUND_READS", 2)?,
        };
        if timings.provider_timeout >= timings.lease {
            return Err(ConfigError::Invalid {
                name: "PROVIDER_TIMEOUT_MS",
                rule: "must be shorter than LEASE_MS, so a live request ends before recovery",
            });
        }
        Ok(Self {
            database_url: environment.required("DATABASE_URL")?.to_owned(),
            paystack: PaystackConfig {
                base_url: environment.base_url("PAYSTACK_BASE_URL")?,
                secret_key,
            },
            stitch_express: StitchExpressConfig {
                base_url: environment.base_url("STITCH_EXPRESS_BASE_URL")?,
                client_id,
                client_secret: environment
                    .required("STITCH_EXPRESS_CLIENT_SECRET")?
                    .to_owned(),
                withdrawal_type: withdrawal_type.to_owned(),
            },
            timings,
            defects,
            express_payout_account: ExpressPayoutAccount::from_environment(environment)?,
        })
    }
}

/// The migrate process.
#[derive(Debug, Clone)]
pub struct MigrateConfig {
    /// `DATABASE_URL`.
    pub database_url: String,
    /// `CASHOUT_BOOTSTRAP_TENANT`: a tenant to create if absent.
    pub bootstrap_tenant: Option<String>,
}

impl MigrateConfig {
    /// Reads the migrate configuration.
    ///
    /// # Errors
    /// [`ConfigError::Missing`] without `DATABASE_URL`.
    pub fn from_environment(environment: &Environment) -> Result<Self, ConfigError> {
        Ok(Self {
            database_url: environment.required("DATABASE_URL")?.to_owned(),
            bootstrap_tenant: environment
                .optional("CASHOUT_BOOTSTRAP_TENANT")
                .map(str::to_owned),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKER: [(&str, &str); 6] = [
        ("DATABASE_URL", "postgres://localhost/cashout"),
        ("PAYSTACK_BASE_URL", "http://paystack.test"),
        ("PAYSTACK_SECRET_KEY", "paystack-test-0123456789"),
        ("STITCH_EXPRESS_BASE_URL", "http://stitch.test"),
        ("STITCH_EXPRESS_CLIENT_ID", "test-client"),
        ("STITCH_EXPRESS_CLIENT_SECRET", "secret"),
    ];

    fn worker_with(extra: &[(&'static str, &'static str)]) -> Result<WorkerConfig, ConfigError> {
        let mut pairs: Vec<(&str, &str)> = WORKER.to_vec();
        pairs.extend_from_slice(extra);
        WorkerConfig::from_environment(&Environment::from_pairs(pairs))
    }

    #[test]
    fn worker_accepts_test_keys() {
        assert!(worker_with(&[]).is_ok());
    }

    #[test]
    fn live_paystack_key_needs_its_flag() {
        let refused = worker_with(&[("PAYSTACK_SECRET_KEY", concat!("sk", "_live_0123456789"))]);
        assert!(matches!(
            refused,
            Err(ConfigError::Invalid {
                name: "PAYSTACK_SECRET_KEY",
                ..
            })
        ));
        let allowed = worker_with(&[
            ("PAYSTACK_SECRET_KEY", concat!("sk", "_live_0123456789")),
            ("PAYSTACK_ALLOW_LIVE", "true"),
        ]);
        assert!(allowed.is_ok());
    }

    #[test]
    fn live_stitch_client_needs_its_flag() {
        let refused = worker_with(&[("STITCH_EXPRESS_CLIENT_ID", "live-client")]);
        assert!(matches!(
            refused,
            Err(ConfigError::Invalid {
                name: "STITCH_EXPRESS_CLIENT_ID",
                ..
            })
        ));
    }

    #[test]
    fn defects_are_refused_with_live_keys() {
        let refused = worker_with(&[
            ("PAYSTACK_SECRET_KEY", concat!("sk", "_live_0123456789")),
            ("PAYSTACK_ALLOW_LIVE", "true"),
            ("CASHOUT_DEFECT_RETRY_UNKEYED", "true"),
        ]);
        assert!(matches!(
            refused,
            Err(ConfigError::Invalid {
                name: "CASHOUT_DEFECT_*",
                ..
            })
        ));
    }

    const API: [(&str, &str); 2] = [
        ("DATABASE_URL", "postgres://localhost/cashout"),
        ("JWT_HS256_SECRET", "a-development-secret-of-32-bytes!"),
    ];

    fn api_with(extra: &[(&'static str, &'static str)]) -> Result<ApiConfig, ConfigError> {
        let mut pairs: Vec<(&str, &str)> = API.to_vec();
        pairs.extend_from_slice(extra);
        ApiConfig::from_environment(&Environment::from_pairs(pairs))
    }

    #[test]
    fn skip_balance_defect_is_refused_with_live_keys() {
        assert!(api_with(&[("CASHOUT_DEFECT_SKIP_BALANCE_CHECK", "true")]).is_ok());
        for live in ["PAYSTACK_ALLOW_LIVE", "STITCH_EXPRESS_ALLOW_LIVE"] {
            let refused = api_with(&[
                ("CASHOUT_DEFECT_SKIP_BALANCE_CHECK", "true"),
                (live, "true"),
            ]);
            assert!(
                matches!(
                    refused,
                    Err(ConfigError::Invalid {
                        name: "CASHOUT_DEFECT_*",
                        ..
                    })
                ),
                "{live}"
            );
        }
    }

    #[test]
    fn every_defect_is_refused_with_live_keys_by_both_processes() {
        for defect in [
            "CASHOUT_DEFECT_RETRY_UNKEYED",
            "CASHOUT_DEFECT_RELEASE_ON_UNKNOWN",
            "CASHOUT_DEFECT_FRESH_KEY_PER_RETRY",
            "CASHOUT_DEFECT_SKIP_BALANCE_CHECK",
        ] {
            let environment =
                Environment::from_pairs([(defect, "true"), ("STITCH_EXPRESS_ALLOW_LIVE", "true")]);
            assert!(
                SeededDefects::from_environment(&environment).is_err(),
                "{defect}"
            );
            let refused = worker_with(&[
                (defect, "true"),
                ("STITCH_EXPRESS_CLIENT_ID", "live-client"),
                ("STITCH_EXPRESS_ALLOW_LIVE", "true"),
            ]);
            assert!(refused.is_err(), "{defect}");
        }
    }

    #[test]
    fn express_payout_account_needs_both_parts() {
        assert!(matches!(
            api_with(&[("STITCH_EXPRESS_PAYOUT_BANK_CODE", "250655")]),
            Err(ConfigError::Missing("STITCH_EXPRESS_PAYOUT_ACCOUNT_NUMBER"))
        ));
        let configured = api_with(&[
            ("STITCH_EXPRESS_PAYOUT_BANK_CODE", "250655"),
            ("STITCH_EXPRESS_PAYOUT_ACCOUNT_NUMBER", "0123456789"),
        ]);
        assert_eq!(
            configured
                .ok()
                .and_then(|config| config.express_payout_account),
            BankCode::parse("250655")
                .ok()
                .zip(AccountNumber::parse("0123456789").ok())
                .map(|(bank_code, account_number)| ExpressPayoutAccount {
                    bank_code,
                    account_number,
                })
        );
    }

    #[test]
    fn provider_timeout_must_be_below_lease() {
        let refused = worker_with(&[("LEASE_MS", "1000"), ("PROVIDER_TIMEOUT_MS", "1000")]);
        assert!(matches!(
            refused,
            Err(ConfigError::Invalid {
                name: "PROVIDER_TIMEOUT_MS",
                ..
            })
        ));
    }

    #[test]
    fn api_needs_some_authentication() {
        let refused = ApiConfig::from_environment(&Environment::from_pairs([(
            "DATABASE_URL",
            "postgres://x",
        )]));
        assert!(matches!(refused, Err(ConfigError::Missing(_))));
        let short = ApiConfig::from_environment(&Environment::from_pairs([
            ("DATABASE_URL", "postgres://x"),
            ("JWT_HS256_SECRET", "short"),
        ]));
        assert!(matches!(
            short,
            Err(ConfigError::Invalid {
                name: "JWT_HS256_SECRET",
                ..
            })
        ));
    }

    #[test]
    fn malformed_flags_are_refused() {
        let refused = worker_with(&[("CASHOUT_DEFECT_RETRY_UNKEYED", "yes")]);
        assert!(matches!(
            refused,
            Err(ConfigError::Invalid {
                name: "CASHOUT_DEFECT_RETRY_UNKEYED",
                ..
            })
        ));
    }
}
