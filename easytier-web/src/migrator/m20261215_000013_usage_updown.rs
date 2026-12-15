use sea_orm_migration::prelude::*;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261215_000013_usage_updown"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Traffic usage accounting switched from per-connection tunnel bytes
        // (counted once per reporter, so relayed traffic was double-counted,
        // no direction split) to user-IP <-> agent inner-packet bytes reported
        // incrementally by agents. The old numbers are invalid under the new
        // semantics, so the usage table is reset and every quota ban lifted on
        // upgrade (see the design blueprint, D9).
        //
        // Order matters: DELETE runs before the columns are added, so it does
        // not depend on them. Raw SQL + tolerated duplicate-column errors,
        // same pattern as m20260927_000011_ban_and_audit: the SQLite backend
        // renders bool alter-table defaults as NULL and cannot merge two
        // column adds in one ALTER. `banned`/`banned_at` are guaranteed to
        // exist by m20260927_000011, which always runs before this one.
        let stmts = [
            "DELETE FROM traffic_usage",
            "ALTER TABLE traffic_usage ADD COLUMN upload_bytes BIGINT NOT NULL DEFAULT 0",
            "ALTER TABLE traffic_usage ADD COLUMN download_bytes BIGINT NOT NULL DEFAULT 0",
            "UPDATE ip_whitelist SET banned = 0, banned_at = NULL WHERE banned = 1",
        ];
        let conn = manager.get_connection();
        for stmt in stmts {
            if let Err(e) = conn.execute_unprepared(stmt).await {
                let msg = e.to_string();
                if !msg.contains("duplicate column name") && !msg.contains("already exists") {
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // The usage rows were cleared on the way up and `bytes` keeps the
        // up+down total, so dropping the split columns loses no live data —
        // but the DELETE cannot be undone (old rows are gone by design).
        let conn = manager.get_connection();
        conn.execute_unprepared("ALTER TABLE traffic_usage DROP COLUMN download_bytes")
            .await?;
        conn.execute_unprepared("ALTER TABLE traffic_usage DROP COLUMN upload_bytes")
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use sea_orm::{
        ActiveModelTrait as _, ColumnTrait as _, ConnectionTrait as _, EntityTrait as _,
        QueryFilter as _, Set, Statement,
    };
    use sea_orm_migration::MigratorTrait as _;

    use crate::db::Db;
    use crate::migrator::Migrator;

    /// Spin up a SQLite connection without running any migration — mirrors
    /// `Db::prepare_db`, which stays private to `Db`.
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
            .join(format!(
                "et-web-mig-test-{}-{}.db",
                tag,
                std::process::id()
            ))
            .to_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn test_migration_upgrades_old_db() {
        let path = temp_db_path("old");
        let conn = raw_connect(&path).await;

        // 1. Old DB: migrate only up to the last pre-usage migration
        //    (m20260928_000012_...). `Migrator::up` takes a step count, so
        //    derive it from the target migration's position.
        let target = "m20260928_000012_usage_range_index";
        let steps = Migrator::migrations()
            .iter()
            .position(|m| m.name() == target)
            .expect("target migration registered") as u32
            + 1;
        Migrator::up(&conn, Some(steps)).await.unwrap();

        // 2. Old-shape data: usage rows without upload/download columns and a
        //    banned whitelist entry. comment/created_by are written as
        //    non-NULL because sea-query renders the migration's
        //    `string(..).null()` as "NOT NULL NULL" (enforced NOT NULL).
        conn.execute_unprepared(
            "INSERT INTO traffic_usage (ip, period_type, period_key, bytes, updated_at) VALUES \
             ('10.0.0.5', 'hour', '2026-12-14T10', 12345, '2026-12-14T10:00:00+08:00'), \
             ('10.0.0.7', 'hour', '2026-12-14T11', 999, '2026-12-14T11:00:00+08:00')",
        )
        .await
        .unwrap();
        conn.execute_unprepared(
            "INSERT INTO ip_whitelist (ip, comment, hostname, created_by, created_at, banned, banned_at) VALUES \
             ('10.0.0.5', 'old', NULL, 'admin', '2026-12-01T00:00:00+08:00', 1, '2026-12-02T00:00:00+08:00')",
        )
        .await
        .unwrap();

        // 3. Upgrade to the new migration.
        Migrator::up(&conn, None).await.unwrap();

        // 4a. Old usage rows are gone.
        let remaining: i64 = conn
            .query_one(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT COUNT(*) AS n FROM traffic_usage",
            ))
            .await
            .unwrap()
            .map(|r| r.try_get("", "n").unwrap())
            .unwrap();
        assert_eq!(remaining, 0, "old usage rows must be cleared");

        // 4b. Both new columns exist.
        let cols: Vec<String> = conn
            .query_all(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT name FROM pragma_table_info('traffic_usage')",
            ))
            .await
            .unwrap()
            .iter()
            .map(|r| r.try_get::<String>("", "name").unwrap())
            .collect();
        assert!(
            cols.contains(&"upload_bytes".to_string()),
            "upload_bytes column missing: {:?}",
            cols
        );
        assert!(
            cols.contains(&"download_bytes".to_string()),
            "download_bytes column missing: {:?}",
            cols
        );

        // 4c. The banned IP is released.
        let wl = crate::db::entity::ip_whitelist::Entity::find()
            .filter(crate::db::entity::ip_whitelist::Column::Ip.eq("10.0.0.5"))
            .one(&conn)
            .await
            .unwrap()
            .unwrap();
        assert!(!wl.banned, "banned must be lifted");
        assert!(wl.banned_at.is_none(), "banned_at must be cleared");

        // 5. The entity can read the new columns on the upgraded schema.
        let inserted = crate::db::entity::traffic_usage::ActiveModel {
            ip: Set("10.0.0.9".to_string()),
            period_type: Set("hour".to_string()),
            period_key: Set("2026-12-15T10".to_string()),
            bytes: Set(300),
            upload_bytes: Set(100),
            download_bytes: Set(200),
            updated_at: Set(chrono::Local::now().fixed_offset()),
            ..Default::default()
        };
        let row = inserted.insert(&conn).await.unwrap();
        assert_eq!(row.upload_bytes, 100);
        assert_eq!(row.download_bytes, 200);
        assert_eq!(row.bytes, 300);

        drop(conn);
        let _ = std::fs::remove_file(&path);
    }

    /// A brand-new in-memory DB migrates cleanly to the final schema (fresh
    /// installs never see the intermediate old shape).
    #[tokio::test]
    async fn test_fresh_db_migrates() {
        let db = Db::memory_db().await;
        let cols: Vec<String> = db
            .orm_db()
            .query_all(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT name FROM pragma_table_info('traffic_usage')",
            ))
            .await
            .unwrap()
            .iter()
            .map(|r| r.try_get::<String>("", "name").unwrap())
            .collect();
        assert!(cols.contains(&"upload_bytes".to_string()));
        assert!(cols.contains(&"download_bytes".to_string()));
    }
}
