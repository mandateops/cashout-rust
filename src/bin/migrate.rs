//! Applies the schema (`migrate`) or rolls back one version (`migrate down`), then creates the
//! bootstrap tenant if one is configured.

use std::process::ExitCode;

use cashout::config::{Environment, MigrateConfig};
use cashout::entities::tenants;
use cashout::migration::Migrator;
use cashout::telemetry;
use chrono::Utc;
use sea_orm::sea_query::OnConflict;
use sea_orm::{ActiveValue, Database, DatabaseConnection, DbErr, EntityTrait};
use sea_orm_migration::MigratorTrait;

async fn bootstrap(database: &DatabaseConnection, tenant: &str) -> Result<(), DbErr> {
    tenants::Entity::insert(tenants::ActiveModel {
        id: ActiveValue::Set(tenant.to_owned()),
        created_at: ActiveValue::Set(Utc::now()),
    })
    .on_conflict(
        OnConflict::column(tenants::Column::Id)
            .do_nothing()
            .to_owned(),
    )
    .exec_without_returning(database)
    .await?;
    Ok(())
}

async fn run(config: &MigrateConfig, down: bool) -> Result<(), DbErr> {
    let database = Database::connect(&config.database_url).await?;
    if down {
        return Migrator::down(&database, Some(1)).await;
    }
    Migrator::up(&database, None).await?;
    if let Some(tenant) = &config.bootstrap_tenant {
        bootstrap(&database, tenant).await?;
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let config = match MigrateConfig::from_environment(&Environment::from_process()) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("configuration refused: {error}");
            return ExitCode::from(2);
        }
    };
    telemetry::init();
    let down = std::env::args().nth(1).as_deref() == Some("down");
    match run(&config, down).await {
        Ok(()) => {
            tracing::info!(down, "migration complete");
            ExitCode::SUCCESS
        }
        Err(error) => {
            tracing::error!(error = %error, "migration failed");
            ExitCode::FAILURE
        }
    }
}
