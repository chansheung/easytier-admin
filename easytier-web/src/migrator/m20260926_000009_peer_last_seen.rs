use sea_orm_migration::{prelude::*, schema::*};

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20260926_000009_peer_last_seen"
    }
}

#[derive(DeriveIden)]
enum PeerLastSeen {
    Table,
    Id,
    Ip,
    Hostname,
    LastSeen,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(PeerLastSeen::Table)
                    .if_not_exists()
                    .col(pk_auto(PeerLastSeen::Id))
                    .col(string(PeerLastSeen::Ip).not_null().unique_key())
                    .col(string_null(PeerLastSeen::Hostname))
                    .col(timestamp_with_time_zone(PeerLastSeen::LastSeen).not_null())
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(PeerLastSeen::Table).to_owned())
            .await
    }
}
