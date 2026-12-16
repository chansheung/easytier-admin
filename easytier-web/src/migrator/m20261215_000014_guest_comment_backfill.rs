use sea_orm_migration::prelude::*;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20261215_000014_guest_comment_backfill"
    }
}

/// Backfill guest whitelist comments: rows auto-created for a guest secret
/// used to carry the hardcoded marker "guest secret"; rewrite them to the
/// issuing secret's name so the whitelist/quota views show the guest's
/// actual name (e.g. 10.0.210.21 -> "曹家辉" instead of "guest secret").
/// Only rows still carrying the marker AND linked to a live secret with a
/// non-empty name are touched: manually edited comments, unlinked rows and
/// dangling secret references are left alone, and after one run no row
/// matches the WHERE clause any more (so re-running is a no-op).
const BACKFILL_SQL: &str = "\
UPDATE ip_whitelist \
SET comment = (SELECT name FROM network_secrets s WHERE s.id = ip_whitelist.network_secret_id) \
WHERE comment = 'guest secret' \
  AND network_secret_id IS NOT NULL \
  AND EXISTS (SELECT 1 FROM network_secrets s WHERE s.id = ip_whitelist.network_secret_id AND s.name != '')";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        conn.execute_unprepared(BACKFILL_SQL).await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        // Data-only backfill; reverting would only replace real guest names
        // with the generic marker again.
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use sea_orm::{ColumnTrait as _, ConnectionTrait as _, EntityTrait as _, QueryFilter as _};
    use sea_orm_migration::MigratorTrait as _;

    use super::BACKFILL_SQL;
    use crate::db::entity::ip_whitelist;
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
                "et-web-mig-{}-{}.db",
                tag,
                std::process::id()
            ))
            .to_str()
            .unwrap()
            .to_string()
    }

    /// Remove the file-backed SQLite DB plus its WAL companions — same
    /// approach as `remove_db_files` in traffic.rs tests: pooled
    /// connections close asynchronously after `drop(conn)`, so the
    /// `-wal`/`-shm` files can outlive it and must not leak into the
    /// next run.
    fn remove_db_files(path: &str) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{}-wal", path));
        let _ = std::fs::remove_file(format!("{}-shm", path));
    }

    async fn comment_of(conn: &sea_orm::DatabaseConnection, ip: &str) -> Option<String> {
        ip_whitelist::Entity::find()
            .filter(ip_whitelist::Column::Ip.eq(ip))
            .one(conn)
            .await
            .unwrap()
            .and_then(|r| r.comment)
    }

    #[tokio::test]
    async fn test_backfill_rewrites_guest_marker_comments() {
        let path = temp_db_path("backfill");
        let conn = raw_connect(&path).await;

        // 1. Old DB: migrate only up to the last pre-backfill migration
        //    (m20261215_000013_usage_updown).
        let target = "m20261215_000013_usage_updown";
        let steps = Migrator::migrations()
            .iter()
            .position(|m| m.name() == target)
            .expect("target migration registered") as u32
            + 1;
        Migrator::up(&conn, Some(steps)).await.unwrap();

        // 2. Old-shape data: two guest secrets (one with an empty name) and
        //    whitelist rows covering every case the backfill must tell apart.
        conn.execute_unprepared(
            "INSERT INTO network_secrets (name, secret, created_by, is_active, expires_at, created_at) VALUES \
             ('曹家辉', 'sec-caojiahui', 'admin', 1, '2027-01-01T00:00:00+08:00', '2026-12-01T00:00:00+08:00'), \
             ('', 'sec-emptyname', 'admin', 1, '2027-01-01T00:00:00+08:00', '2026-12-01T00:00:00+08:00')",
        )
        .await
        .unwrap();
        conn.execute_unprepared(
            "INSERT INTO ip_whitelist (ip, comment, hostname, network_secret_id, created_by, created_at, banned, banned_at) VALUES \
             ('10.0.210.21', 'guest secret', NULL, 1, 'admin', '2026-12-01T00:00:00+08:00', 0, NULL), \
             ('10.0.210.22', 'guest secret', NULL, 2, 'admin', '2026-12-01T00:00:00+08:00', 0, NULL), \
             ('10.0.210.23', '手动备注', NULL, 1, 'admin', '2026-12-01T00:00:00+08:00', 0, NULL), \
             ('10.0.210.24', 'guest secret', NULL, NULL, 'admin', '2026-12-01T00:00:00+08:00', 0, NULL), \
             ('10.0.210.25', 'guest secret', NULL, 999, 'admin', '2026-12-01T00:00:00+08:00', 0, NULL)",
        )
        .await
        .unwrap();

        // 3. Upgrade to the new migration (only 000014 is still pending).
        Migrator::up(&conn, None).await.unwrap();

        // 4. Marker rows linked to a named secret are rewritten...
        assert_eq!(comment_of(&conn, "10.0.210.21").await.as_deref(), Some("曹家辉"));
        // ...a linked secret with an empty name leaves the marker alone...
        assert_eq!(comment_of(&conn, "10.0.210.22").await.as_deref(), Some("guest secret"));
        // ...manually edited comments are untouched...
        assert_eq!(comment_of(&conn, "10.0.210.23").await.as_deref(), Some("手动备注"));
        // ...unlinked rows keep the marker...
        assert_eq!(comment_of(&conn, "10.0.210.24").await.as_deref(), Some("guest secret"));
        // ...and so do rows whose secret was deleted (dangling reference).
        assert_eq!(comment_of(&conn, "10.0.210.25").await.as_deref(), Some("guest secret"));

        // 5. Idempotent: re-running the raw UPDATE rewrites nothing.
        conn.execute_unprepared(BACKFILL_SQL).await.unwrap();
        assert_eq!(comment_of(&conn, "10.0.210.21").await.as_deref(), Some("曹家辉"));
        assert_eq!(comment_of(&conn, "10.0.210.23").await.as_deref(), Some("手动备注"));
        assert_eq!(comment_of(&conn, "10.0.210.22").await.as_deref(), Some("guest secret"));

        drop(conn);
        remove_db_files(&path);
    }

    /// A brand-new in-memory DB migrates cleanly to the final schema (the
    /// backfill is a no-op on empty tables, but must not fail).
    #[tokio::test]
    async fn test_fresh_db_migrates() {
        let db = crate::db::Db::memory_db().await;
        let n: i64 = ip_whitelist::Entity::find()
            .all(db.orm_db())
            .await
            .unwrap()
            .len() as i64;
        assert_eq!(n, 0);
    }
}
