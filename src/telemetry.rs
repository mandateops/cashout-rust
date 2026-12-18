//! Logging set-up shared by every process. Logs carry identifiers, never secrets or tokens.

/// The default filter: application events at `info`, database statements only when they fail.
const DEFAULT_FILTER: &str = "info,sqlx=warn,sea_orm=warn";

use tracing_subscriber::EnvFilter;

/// Starts structured logging, filtered by `RUST_LOG` (default [`DEFAULT_FILTER`]).
pub fn init() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}
