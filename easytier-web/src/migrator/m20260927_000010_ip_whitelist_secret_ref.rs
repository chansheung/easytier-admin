use sea_orm_migration::{prelude::*, schema::*};

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20260927_000010_ip_whitelist_secret_ref"
    }
}

#[derive(DeriveIden)]
enum IpWhitelist {
    Table,
    NetworkSecretId,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // links a guest whitelist row to the network secret that issued it,
        // so client-config generation uses the guest credential instead of
        // the main network secret
        manager
            .alter_table(
                Table::alter()
                    .table(IpWhitelist::Table)
                    .add_column_if_not_exists(big_integer_null(IpWhitelist::NetworkSecretId))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(IpWhitelist::Table)
                    .drop_column(IpWhitelist::NetworkSecretId)
                    .to_owned(),
            )
            .await
    }
}
