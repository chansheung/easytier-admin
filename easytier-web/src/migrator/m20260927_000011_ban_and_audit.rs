use sea_orm_migration::prelude::*;

pub struct Migration;

impl MigrationName for Migration {
    fn name(&self) -> &str {
        "m20260927_000011_ban_and_audit"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Raw SQL: the SQLite backend renders bool alter-table defaults as
        // NULL ("Cannot add a NOT NULL column with default value NULL") and
        // cannot combine two column adds in one ALTER. Errors are tolerated
        // so a partially-applied earlier attempt can complete.
        let stmts = [
            "ALTER TABLE ip_whitelist ADD COLUMN banned BOOLEAN NOT NULL DEFAULT 0",
            "ALTER TABLE ip_whitelist ADD COLUMN banned_at TEXT",
            "CREATE TABLE IF NOT EXISTS admin_audit_log (\
             id INTEGER PRIMARY KEY AUTOINCREMENT, \
             event TEXT NOT NULL, \
             ip TEXT, \
             actor TEXT, \
             detail TEXT, \
             created_at TEXT NOT NULL)",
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
        let conn = manager.get_connection();
        conn.execute_unprepared("DROP TABLE IF EXISTS admin_audit_log").await?;
        conn.execute_unprepared("ALTER TABLE ip_whitelist DROP COLUMN banned_at").await?;
        conn.execute_unprepared("ALTER TABLE ip_whitelist DROP COLUMN banned").await?;
        Ok(())
    }
}
