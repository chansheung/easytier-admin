use sea_orm_migration::prelude::*;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20260928_000012_usage_range_index"
    }
}

#[derive(DeriveIden)]
enum TrafficUsage {
    Table,
    PeriodType,
    PeriodKey,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Range scans for the per-IP usage view and the retention pruner:
        // "WHERE period_type='hour' AND period_key BETWEEN ? AND ?". The
        // existing unique index is (ip, period_type, period_key) and cannot
        // serve a pure time-range query.
        manager
            .create_index(
                Index::create()
                    .name("idx_traffic_usage_period_key")
                    .table(TrafficUsage::Table)
                    .col(TrafficUsage::PeriodType)
                    .col(TrafficUsage::PeriodKey)
                    .if_not_exists()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_index(
                Index::drop()
                    .name("idx_traffic_usage_period_key")
                    .to_owned(),
            )
            .await
    }
}
