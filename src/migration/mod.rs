//! Schema migrations, written with the SeaORM schema builder.

use sea_orm_migration::prelude::*;

mod m0001_schema;

/// Every migration, in order.
#[derive(Debug)]
pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(m0001_schema::Migration)]
    }
}

/// The schema version this build reads and writes; readiness fails on any other.
pub const SCHEMA_VERSION: &str = "m0001_schema";
