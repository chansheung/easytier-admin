use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "traffic_usage")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub ip: String,
    pub period_type: String,
    pub period_key: String,
    /// total = upload + download; kept as the quota / prune / compatibility
    /// column (see migration m20261215_000013_usage_updown)
    pub bytes: i64,
    /// user -> agent direction
    pub upload_bytes: i64,
    /// agent -> user direction
    pub download_bytes: i64,
    pub updated_at: chrono::DateTime<chrono::FixedOffset>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
