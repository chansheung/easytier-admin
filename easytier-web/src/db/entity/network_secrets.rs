use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "network_secrets")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub name: String,
    pub secret: String,
    pub created_by: String,
    pub is_active: bool,
    pub expires_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    pub created_at: chrono::DateTime<chrono::FixedOffset>,
    /// JSON array of agent virtual IPs allowed to accept guests with this
    /// secret, e.g. `["10.0.210.2"]`. NULL = every agent. Parsed with
    /// `guest_secrets::parse_allowed_agents`; never read as-is elsewhere.
    pub allowed_agents: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
