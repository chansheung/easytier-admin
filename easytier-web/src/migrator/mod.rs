use sea_orm_migration::prelude::*;

mod m20241029_000001_init;
mod m20250528_000002_admin;
mod m20250530_000003_network_secrets;
mod m20250530_000004_ip_whitelist;
mod m20250531_000005_ip_whitelist_hostname;
mod m20250602_000006_agent_nodes;
mod m20250623_000007_traffic;
mod m20250623_000008_traffic_indexes;
mod m20260926_000009_peer_last_seen;
mod m20260927_000010_ip_whitelist_secret_ref;
mod m20260927_000011_ban_and_audit;
mod m20260928_000012_usage_range_index;
mod m20261215_000013_usage_updown;
mod m20261215_000014_guest_comment_backfill;
mod m20261217_000015_network_secrets_scope;
pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20241029_000001_init::Migration),
            Box::new(m20250528_000002_admin::Migration),
            Box::new(m20250530_000003_network_secrets::Migration),
            Box::new(m20250530_000004_ip_whitelist::Migration),
            Box::new(m20250531_000005_ip_whitelist_hostname::Migration),
            Box::new(m20250602_000006_agent_nodes::Migration),
            Box::new(m20250623_000007_traffic::Migration),
            Box::new(m20250623_000008_traffic_indexes::Migration),
            Box::new(m20260926_000009_peer_last_seen::Migration),
            Box::new(m20260927_000010_ip_whitelist_secret_ref::Migration),
            Box::new(m20260927_000011_ban_and_audit::Migration),
            Box::new(m20260928_000012_usage_range_index::Migration),
            Box::new(m20261215_000013_usage_updown::Migration),
            Box::new(m20261215_000014_guest_comment_backfill::Migration),
            Box::new(m20261217_000015_network_secrets_scope::Migration),
        ]
    }
}
