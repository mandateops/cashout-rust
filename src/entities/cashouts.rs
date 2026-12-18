//! `cashouts` table.

use sea_orm::entity::prelude::*;

/// One logical cash-out. Its terms are frozen at creation; only lifecycle columns change.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "cashouts")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub tenant_id: String,
    pub owner: String,
    pub initiated_by: String,
    pub client_reference: String,
    pub rail: String,
    pub destination_id: Uuid,
    pub holder_name: String,
    pub account_number: String,
    pub bank_code: String,
    pub currency: String,
    pub amount_minor: i64,
    #[sea_orm(unique)]
    pub provider_reference: String,
    pub attempt_reference: String,
    pub state: String,
    pub attempts: i32,
    pub failed_checks: i32,
    pub not_found_reads: i32,
    pub ever_unknown: bool,
    pub transfer_code: Option<String>,
    pub statement_reference: Option<String>,
    pub settled_by: Option<String>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
