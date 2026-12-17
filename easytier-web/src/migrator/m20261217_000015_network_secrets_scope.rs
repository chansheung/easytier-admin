use sea_orm_migration::{prelude::*, schema::*};

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261217_000015_network_secrets_scope"
    }
}

#[derive(DeriveIden)]
enum NetworkSecrets {
    Table,
    AllowedAgents,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // JSON array of agent virtual IPs that may accept guests presenting
        // this secret, e.g. `["10.0.210.2","10.0.210.3"]`. NULL means every
        // agent (the pre-existing behaviour), so existing rows are unaffected.
        manager
            .alter_table(
                Table::alter()
                    .table(NetworkSecrets::Table)
                    .add_column_if_not_exists(text_null(NetworkSecrets::AllowedAgents))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(NetworkSecrets::Table)
                    .drop_column(NetworkSecrets::AllowedAgents)
                    .to_owned(),
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use sea_orm::{ConnectionTrait as _, EntityTrait as _};
    use sea_orm_migration::MigratorTrait as _;

    use crate::db::entity::network_secrets;
    use crate::migrator::Migrator;

    /// Open a SQLite file without running migrations, same as the 000014
    /// migration test.
    async fn raw_connect(path: &str) -> sea_orm::DatabaseConnection {
        use sqlx::{migrate::MigrateDatabase as _, Sqlite};
        if !Sqlite::database_exists(path).await.unwrap_or(false) {
            Sqlite::create_database(path).await.unwrap();
        }
        let pool = sqlx::pool::PoolOptions::new()
            .max_lifetime(None)
            .idle_timeout(None)
            .connect(path)
            .await
            .unwrap();
        sea_orm::SqlxSqliteConnector::from_sqlx_sqlite_pool(pool)
    }

    fn temp_db_path(tag: &str) -> String {
        std::env::temp_dir()
            .join(format!("et-web-mig-{}-{}.db", tag, std::process::id()))
            .to_str()
            .unwrap()
            .to_string()
    }

    fn remove_db_files(path: &str) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{}-wal", path));
        let _ = std::fs::remove_file(format!("{}-shm", path));
    }

    /// A production DB upgraded from the pre-scope schema keeps its existing
    /// rows (scope reads back as NULL = every agent), and the added column
    /// really is nullable: an unscoped insert after the upgrade must succeed.
    #[tokio::test]
    async fn test_migration_upgrades_old_db_with_nullable_scope() {
        let path = temp_db_path("secrets-scope");
        let conn = raw_connect(&path).await;

        let target = "m20261215_000014_guest_comment_backfill";
        let steps = Migrator::migrations()
            .iter()
            .position(|m| m.name() == target)
            .expect("target migration registered") as u32
            + 1;
        Migrator::up(&conn, Some(steps)).await.unwrap();

        // expires_at is written non-NULL by the application; the column was
        // created with the sea-query `.null()` quirk that SQLite still
        // enforces as NOT NULL, so mirror production and give it a value.
        conn.execute_unprepared(
            "INSERT INTO network_secrets (name, secret, created_by, is_active, expires_at, created_at) VALUES \
             ('老访客', 'sec-old', 'admin', 1, '2027-01-01T00:00:00+08:00', '2026-12-01T00:00:00+08:00')",
        )
        .await
        .unwrap();

        Migrator::up(&conn, None).await.unwrap();

        let old = network_secrets::Entity::find()
            .one(&conn)
            .await
            .unwrap()
            .expect("pre-upgrade row must survive");
        assert_eq!(old.secret, "sec-old");
        assert_eq!(old.allowed_agents, None, "existing rows default to every agent");

        // The added column must accept NULL on the upgraded schema too.
        conn.execute_unprepared(
            "UPDATE network_secrets SET allowed_agents = NULL WHERE secret = 'sec-old'",
        )
        .await
        .expect("NULL allowed_agents must be accepted after the upgrade");
        conn.execute_unprepared(
            "UPDATE network_secrets SET allowed_agents = '[\"10.0.210.2\"]' WHERE secret = 'sec-old'",
        )
        .await
        .expect("scoped allowed_agents must be accepted after the upgrade");
        let scoped = network_secrets::Entity::find()
            .one(&conn)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(scoped.allowed_agents.as_deref(), Some(r#"["10.0.210.2"]"#));

        drop(conn);
        remove_db_files(&path);
    }
}
