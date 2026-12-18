//! The API process. `api probe` checks readiness for container health checks.

use std::process::ExitCode;

use cashout::api::{self, AppState};
use cashout::auth::Authenticator;
use cashout::config::{ApiConfig, Environment};
use cashout::telemetry;
use sea_orm::Database;

async fn probe(config: &ApiConfig) -> ExitCode {
    let port = config.listen.port();
    let ready = reqwest::get(format!("http://127.0.0.1:{port}/health/ready")).await;
    match ready {
        Ok(response) if response.status().is_success() => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

async fn shutdown() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let config = match ApiConfig::from_environment(&Environment::from_process()) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("configuration refused: {error}");
            return ExitCode::from(2);
        }
    };
    if std::env::args().nth(1).as_deref() == Some("probe") {
        return probe(&config).await;
    }
    telemetry::init();
    if config.skip_balance_check {
        tracing::warn!("seeded defect active: balance checks are skipped");
    }
    let database = match Database::connect(&config.database_url).await {
        Ok(database) => database,
        Err(error) => {
            tracing::error!(error = %error, "database unavailable");
            return ExitCode::FAILURE;
        }
    };
    let state = AppState {
        database,
        authenticator: Authenticator::new(
            config.jwt_secret.as_deref(),
            config.service_tokens.clone(),
        ),
        manual_deposits: config.manual_deposits,
        express_payout_account: config.express_payout_account.clone(),
        skip_balance_check: config.skip_balance_check,
    };
    let listener = match tokio::net::TcpListener::bind(config.listen).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!(error = %error, "cannot listen");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(listen = %config.listen, "api started");
    match axum::serve(listener, api::router(state))
        .with_graceful_shutdown(shutdown())
        .await
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = %error, "server stopped");
            ExitCode::FAILURE
        }
    }
}
