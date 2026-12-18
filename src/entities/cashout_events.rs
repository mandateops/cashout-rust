//! `cashout_events` table.

use sea_orm::entity::prelude::*;

/// An append-only lifecycle event; `id` gives commit order.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "cashout_events")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub cashout_id: Uuid,
    pub kind: String,
    pub attempt: Option<i32>,
    pub key: Option<String>,
    pub sent_terms: Option<Json>,
    pub result: Option<String>,
    pub ended_by: Option<String>,
    pub effect_id: Option<String>,
    pub amount_minor: Option<i64>,
    pub detail: Option<String>,
    pub created_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
