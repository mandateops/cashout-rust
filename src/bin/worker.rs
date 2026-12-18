//! The worker process: the only one that holds provider credentials.

use std::process::ExitCode;
use std::sync::Arc;

use cashout::config::{Environment, WorkerConfig};
use cashout::rails::Rails;
use cashout::rails::paystack::PaystackTransfers;
use cashout::rails::stitch_express::StitchExpressWithdrawals;
use cashout::telemetry;
use cashout::worker::{Worker, WorkerParts};
use sea_orm::Database;

/// The narration sent with every Paystack transfer.
const TRANSFER_REASON: &str = "Cashout payment";

async fn shutdown() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let config = match WorkerConfig::from_environment(&Environment::from_process()) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("configuration refused: {error}");
            return ExitCode::from(2);
        }
    };
    telemetry::init();
    if config.defects != cashout::config::WorkerDefects::default() {
        tracing::warn!(defects = ?config.defects, "seeded defects active");
    }
    let database = match Database::connect(&config.database_url).await {
        Ok(database) => database,
        Err(error) => {
            tracing::error!(error = %error, "database unavailable");
            return ExitCode::FAILURE;
        }
    };
    let transfers =
        match PaystackTransfers::new(config.paystack.clone(), TRANSFER_REASON.to_owned()) {
            Ok(rail) => Arc::new(rail),
            Err(error) => {
                tracing::error!(error = %error, "cannot build the Paystack client");
                return ExitCode::FAILURE;
            }
        };
    let withdrawals = match StitchExpressWithdrawals::new(config.stitch_express.clone()) {
        Ok(rail) => Arc::new(rail),
        Err(error) => {
            tracing::error!(error = %error, "cannot build the Stitch Express client");
            return ExitCode::FAILURE;
        }
    };
    let worker = Worker::new(WorkerParts {
        database,
        rails: Rails {
            withdrawals,
            transfers: transfers.clone(),
            transfer_status: transfers,
        },
        timings: config.timings,
        defects: config.defects,
        express_payout_account: config.express_payout_account.clone(),
        webhook_secret: config.paystack.secret_key.clone(),
    });
    tracing::info!(?config, "worker started");
    worker.run(shutdown()).await;
    ExitCode::SUCCESS
}
