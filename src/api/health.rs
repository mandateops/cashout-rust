//! Liveness and readiness.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use sea_orm_migration::MigratorTrait;
use serde_json::{Value, json};

use super::AppState;
use crate::migration::{Migrator, SCHEMA_VERSION};

/// The process is up.
pub async fn live() -> StatusCode {
    StatusCode::OK
}

/// The database is reachable and its schema is the one this build expects.
pub async fn ready(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    let applied = Migrator::get_applied_migrations(&state.database).await;
    match applied {
        Ok(migrations)
            if migrations.last().map(|migration| migration.name()) == Some(SCHEMA_VERSION) =>
        {
            (
                StatusCode::OK,
                Json(json!({ "schemaVersion": SCHEMA_VERSION })),
            )
        }
        Ok(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "schema_incompatible" })),
        ),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "database_unavailable" })),
        ),
    }
}
