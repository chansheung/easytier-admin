use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "ip_whitelist")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub ip: String,
    pub comment: Option<String>,
    pub hostname: Option<String>,
    /// guest entries: id of the network secret that whitelisted this ip
    pub network_secret_id: Option<i64>,
    pub created_by: String,
    pub created_at: chrono::DateTime<chrono::FixedOffset>,
    /// quota-exceeded ban: row is kept (IP reservation + hostname binding),
    /// but excluded from the exported whitelist until unbanned
    pub banned: bool,
    pub banned_at: Option<chrono::DateTime<chrono::FixedOffset>>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
