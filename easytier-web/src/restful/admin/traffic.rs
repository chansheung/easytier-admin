use axum::{Extension, Json, extract::Query, http::StatusCode};
use serde::Deserialize;
use std::collections::HashMap;

use crate::db::entity::{admin_audit_log, agent_node, ip_whitelist, traffic_quota, traffic_usage};
use crate::db::Db;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder,
    TransactionTrait,
};
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::ActiveValue::Set;
use chrono::{DateTime, Local};

use super::AdminState;
use super::peers::{ReportPeersRequest, ReportedUsage};

/// Marker for "traffic reporting is enabled on this admin instance"; gates
/// whether `process_report` runs. It used to hold the per-(reporter, peer-ip)
/// delta snapshots and the 90s startup cooldown of the old tunnel-byte
/// accounting; both were removed together with that accounting — agents now
/// report per-IP user<->agent increments directly in the request body, so no
/// server-side snapshot state is needed.
pub struct TrafficState;

impl TrafficState {
    pub fn new() -> Self {
        Self
    }
}

fn current_period_key(period_type: &str) -> String {
    let now = Local::now();
    match period_type {
        "hour" => now.format("%Y-%m-%dT%H").to_string(),
        "day" => now.format("%Y-%m-%d").to_string(),
        "week" => now.format("%G-W%V").to_string(),
        "month" => now.format("%Y-%m").to_string(),
        _ => now.format("%Y-%m-%d").to_string(),
    }
}

/// Inclusive hourly-key window covering the current period. Hour keys are
/// 'YYYY-MM-DDTHH' and sort lexicographically, so plain string range
/// filters on period_key are correct.
fn period_window(period_type: &str) -> (String, String) {
    period_window_at(period_type, Local::now())
}

/// `period_window` at a fixed instant: the key range one period sums over.
/// The end key is the current hour — rows only exist for elapsed hours, so
/// [start, now] is exactly "usage so far in this period".
fn period_window_at(period_type: &str, now: DateTime<Local>) -> (String, String) {
    let (start, _end) = period_bounds_at(period_type, now);
    (
        start.format("%Y-%m-%dT%H").to_string(),
        now.format("%Y-%m-%dT%H").to_string(),
    )
}

/// (start, end) of the current period at a fixed instant, `end` exclusive —
/// the next period start, i.e. the moment the usage counters reset. The
/// period semantics match `period_window_at`: hour = the current clock
/// hour, day = the current calendar day, week = the Monday-based calendar
/// week, month = the calendar month; unknown types fall back to day.
fn period_bounds_at(period_type: &str, now: DateTime<Local>) -> (DateTime<Local>, DateTime<Local>) {
    use chrono::{Datelike as _, Timelike as _};
    let naive = now.naive_local();
    let start_naive = match period_type {
        "hour" => naive
            .date()
            .and_hms_opt(naive.hour(), 0, 0)
            .expect("valid wall time"),
        "week" => {
            let d = naive.date();
            let monday = d - chrono::Duration::days(d.weekday().num_days_from_monday() as i64);
            monday.and_hms_opt(0, 0, 0).expect("valid wall time")
        }
        "month" => chrono::NaiveDate::from_ymd_opt(naive.year(), naive.month(), 1)
            .expect("valid date")
            .and_hms_opt(0, 0, 0)
            .expect("valid wall time"),
        // day and unknown
        _ => naive.date().and_hms_opt(0, 0, 0).expect("valid wall time"),
    };
    let end_naive = match period_type {
        "hour" => start_naive + chrono::Duration::hours(1),
        "week" => start_naive + chrono::Duration::days(7),
        // Calendar arithmetic: a month ends on the 1st of the next month
        // (handles 28/29/30/31-day months and year rollover).
        "month" => start_naive
            .date()
            .checked_add_months(chrono::Months::new(1))
            .expect("valid month")
            .and_hms_opt(0, 0, 0)
            .expect("valid wall time"),
        // day and unknown
        _ => start_naive + chrono::Duration::days(1),
    };
    (local_from_naive(start_naive), local_from_naive(end_naive))
}

/// Interpret a wall-clock (naive) datetime in the machine's local zone.
/// Every input here is derived from a real instant, and the deployment
/// zones (Asia/Shanghai, UTC) have no DST, so the mapping is a plain
/// Single; the fallbacks only keep exotic DST zones from panicking.
fn local_from_naive(naive: chrono::NaiveDateTime) -> DateTime<Local> {
    use chrono::TimeZone as _;
    match Local.from_local_datetime(&naive) {
        chrono::MappedLocalTime::Single(dt) => dt,
        // Fold: either mapping preserves the calendar semantics.
        chrono::MappedLocalTime::Ambiguous(dt, _) => dt,
        // Gap: the nudged wall time maps cleanly; the last resort (reading
        // the wall time as UTC) cannot fail.
        chrono::MappedLocalTime::None => Local
            .from_local_datetime(&(naive + chrono::Duration::hours(1)))
            .earliest()
            .unwrap_or_else(|| Local.from_utc_datetime(&naive)),
    }
}

/// RFC3339 with second precision and an explicit numeric offset, e.g.
/// "2026-12-18T00:00:00+08:00": ECMAScript only guarantees `Date.parse` for
/// this shape (the entity default serde emits 6 fraction digits, which JS
/// engines may reject), and the numeric offset makes each value an
/// absolute instant, independent of the reader's zone.
fn rfc3339_secs<Tz: chrono::TimeZone>(t: DateTime<Tz>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

/// Sum the hourly rows inside the current period window for one IP, i.e.
/// that IP's usage so far in this hour/day/week/month. Propagates database
/// errors instead of returning a silent 0 — a silent 0 under-counts the
/// current period here and could wrongly lift a quota ban in the
/// auto-unban sweeper.
async fn sum_hourly_window<C: ConnectionTrait>(
    conn: &C,
    ip: &str,
    period_type: &str,
) -> Result<i64, sea_orm::DbErr> {
    let (start, end) = period_window(period_type);
    sum_hourly_window_keys(conn, ip, &start, &end).await
}

/// The query behind `sum_hourly_window`: the hourly rows of one IP whose
/// keys fall in the inclusive [start_key, end_key] range, summed. Kept as
/// its own function so the quota listing can run the enforcement's exact
/// query (same keys, same sum) at a fixed `now`.
async fn sum_hourly_window_keys<C: ConnectionTrait>(
    conn: &C,
    ip: &str,
    start_key: &str,
    end_key: &str,
) -> Result<i64, sea_orm::DbErr> {
    let rows = traffic_usage::Entity::find()
        .filter(traffic_usage::Column::Ip.eq(ip))
        .filter(traffic_usage::Column::PeriodType.eq("hour"))
        .filter(traffic_usage::Column::PeriodKey.gte(start_key))
        .filter(traffic_usage::Column::PeriodKey.lte(end_key))
        .all(conn)
        .await?;
    Ok(rows.iter().map(|r| r.bytes).sum())
}

/// Accumulate `up` (user -> agent) / `down` (agent -> user) byte increments
/// into the IP's current-hour row, keeping `bytes == upload + download`.
/// One atomic `INSERT ... ON CONFLICT DO UPDATE` against the unique index
/// `idx_traffic_usage_ip_period_key` (ip, period_type, period_key): the old
/// UPDATE-then-INSERT sequence let two concurrent first reports for the same
/// (ip, hour) race — both UPDATEs matched no row, one INSERT won, the other
/// hit the unique index and lost its whole delta. With the atomic upsert the
/// conflicting side sums into the existing row instead, so no increment can
/// be lost and `bytes = upload_bytes + download_bytes` keeps holding.
async fn upsert_hour_row<C: ConnectionTrait>(
    conn: &C,
    ip: &str,
    hour_key: &str,
    up: u64,
    down: u64,
) -> Result<(), sea_orm::DbErr> {
    let up_i = up as i64;
    let down_i = down as i64;
    let now = Local::now().fixed_offset();
    let new_row = traffic_usage::ActiveModel {
        ip: Set(ip.to_string()),
        period_type: Set("hour".to_string()),
        period_key: Set(hour_key.to_string()),
        bytes: Set(up_i + down_i),
        upload_bytes: Set(up_i),
        download_bytes: Set(down_i),
        updated_at: Set(now),
        ..Default::default()
    };
    let on_conflict = OnConflict::columns([
        traffic_usage::Column::Ip,
        traffic_usage::Column::PeriodType,
        traffic_usage::Column::PeriodKey,
    ])
    .values([
        (traffic_usage::Column::Bytes, Expr::col(traffic_usage::Column::Bytes).add(up_i + down_i)),
        (traffic_usage::Column::UploadBytes, Expr::col(traffic_usage::Column::UploadBytes).add(up_i)),
        (traffic_usage::Column::DownloadBytes, Expr::col(traffic_usage::Column::DownloadBytes).add(down_i)),
        (traffic_usage::Column::UpdatedAt, Expr::value(now)),
    ])
    .to_owned();
    traffic_usage::Entity::insert(new_row)
        .on_conflict(on_conflict)
        .exec(conn)
        .await
        .map(|_| ())
}

async fn record_audit<C: ConnectionTrait>(
    conn: &C,
    event: &str,
    ip: &str,
    actor: Option<String>,
    detail: String,
) {
    let row = admin_audit_log::ActiveModel {
        event: Set(event.to_string()),
        ip: Set(Some(ip.to_string())),
        actor: Set(actor),
        detail: Set(Some(detail)),
        created_at: Set(Local::now().fixed_offset()),
        ..Default::default()
    };
    if let Err(e) = row.insert(conn).await {
        tracing::error!("Failed to write audit log ({} {}): {}", event, ip, e);
    }
}

/// Why a usage report failed to be processed. The HTTP handler maps this to
/// a non-2xx response so the reporter keeps its local increments and
/// re-sends them next cycle: the core commits its snapshot only after 2xx
/// (see `run_admin_report_cycle` on the core side), so answering success
/// after a lost write would drop that delta permanently.
#[derive(Debug, thiserror::Error)]
pub enum UsageReportError {
    /// The agent_nodes lookup failed, so the reporter could not be verified.
    #[error("failed to look up registered agents: {0}")]
    AgentLookup(sea_orm::DbErr),
    /// Writing the hourly usage row failed.
    #[error("failed to store usage for {ip}: {err}")]
    Upsert { ip: String, err: sea_orm::DbErr },
    /// Loading quotas, summing the period window or writing the ban failed.
    #[error("failed to enforce quota for {ip}: {err}")]
    Quota { ip: String, err: sea_orm::DbErr },
    /// Opening or committing the write transaction failed.
    #[error("usage transaction failed: {0}")]
    Txn(sea_orm::DbErr),
}

/// Apply one agent report: accept only usage reported by a registered agent
/// node (D7), drop entries whose IP belongs to a registered agent
/// (agent<->agent traffic is not user usage), validate each entry's IPv4,
/// then accumulate the increments into the hourly series and enforce quotas.
/// `bytes` keeps the upload+download total, so quota semantics ("limit on
/// the total") are unchanged.
///
/// All writes of one report run in a single transaction and any database
/// failure returns `Err` after rollback: the caller must answer non-2xx so
/// the reporter retries the whole delta. The rollback keeps the report
/// all-or-nothing — without it, a failure after some rows were written
/// would make the retry double-count those rows.
pub async fn process_report(db: &Db, req: &ReportPeersRequest) -> Result<(), UsageReportError> {
    if req.usage.is_empty() {
        return Ok(());
    }

    // The reporter string is formatted from an Ipv4Inet, i.e. may carry a
    // "/24" suffix (same handling as the last_seen path in peers.rs).
    let Some(reporter_ip) = req
        .reporter
        .as_deref()
        .and_then(|s| s.split('/').next())
        .filter(|s| !s.is_empty())
    else {
        tracing::warn!("Usage report without reporter: dropped {} entries", req.usage.len());
        return Ok(());
    };

    let conn = db.orm_db();

    // Only registered agents may report usage. A user node (or the admin's
    // own core) with accounting accidentally enabled would otherwise bill
    // its tunnel traffic to some agent's IP. The agent_nodes table is tiny,
    // so fetch it once and compare after stripping any "/prefix" on both
    // sides (virtual_ip may be stored with or without the network prefix).
    // The lookup stays outside the write transaction so that the
    // transaction stays write-only: databases created by older tooling may
    // still be in rollback-journal mode, where a deferred transaction that
    // starts with a read holds its SHARED lock while waiting for the write
    // lock and can deadlock against another report's commit.
    let agents = match agent_node::Entity::find().all(conn).await {
        Ok(agents) => agents,
        Err(e) => {
            tracing::error!(
                "Failed to look up agent_nodes for {}: {} (usage report rejected)",
                reporter_ip,
                e
            );
            return Err(UsageReportError::AgentLookup(e));
        }
    };
    let agent_ips: std::collections::HashSet<&str> = agents
        .iter()
        .filter_map(|a| a.virtual_ip.split('/').next())
        .filter(|ip| !ip.is_empty())
        .collect();
    if !agent_ips.contains(reporter_ip) {
        tracing::warn!(
            "Usage from unregistered reporter {}: dropped {} entries",
            reporter_ip,
            req.usage.len()
        );
        return Ok(());
    }

    // Validate and aggregate per IP: one report may repeat an IP, and the
    // hour row is unique per (ip, period_type, period_key), so sums keep the
    // upserts minimal and the row count unchanged.
    let per_ip = aggregate_usage(&req.usage);

    let hour_key = current_period_key("hour");
    let txn = conn.begin().await.map_err(UsageReportError::Txn)?;
    let mut failure: Option<UsageReportError> = None;
    for (ip, (up, down)) in per_ip {
        if up == 0 && down == 0 {
            continue;
        }
        // An entry whose IP is a registered agent's virtual IP is
        // agent<->agent traffic, not user usage: drop it. The report itself
        // still succeeds — the reporter commits its whole snapshot on 2xx,
        // so failing here would make it re-send the user entries of the
        // same report and double-count them.
        if agent_ips.contains(ip) {
            tracing::warn!(
                "Usage entry for registered agent IP {}: dropped (agent-to-agent traffic)",
                ip
            );
            continue;
        }
        // Record the hourly series first: it is the single source of truth
        // for both the usage view (arbitrary time windows) and quota checks
        // (each period sums a window of hourly rows).
        if let Err(err) = upsert_hour_row(&txn, ip, &hour_key, up, down).await {
            tracing::error!("Failed to store traffic_usage for {}: {}", ip, err);
            failure = Some(UsageReportError::Upsert { ip: ip.to_string(), err });
            break;
        }
        if let Err(err) = enforce_quotas(&txn, ip).await {
            tracing::error!("Failed to enforce quotas for {}: {}", ip, err);
            failure = Some(UsageReportError::Quota { ip: ip.to_string(), err });
            break;
        }
    }
    match failure {
        None => txn.commit().await.map_err(UsageReportError::Txn),
        Some(err) => {
            if let Err(rb) = txn.rollback().await {
                tracing::warn!("Rollback of failed usage report failed: {}", rb);
            }
            Err(err)
        }
    }
}

/// Validate and aggregate a report's usage entries, keyed by dotted IPv4:
/// entries whose `ip` is not a plain IPv4 address (IPv6, "ip/prefix",
/// garbage) are dropped; repeated IPs are summed with saturation.
fn aggregate_usage(usage: &[ReportedUsage]) -> HashMap<&str, (u64, u64)> {
    let mut per_ip: HashMap<&str, (u64, u64)> = HashMap::new();
    for entry in usage {
        if entry.ip.parse::<std::net::Ipv4Addr>().is_err() {
            tracing::warn!("Usage entry with invalid IPv4 {:?}: ignored", entry.ip);
            continue;
        }
        let agg = per_ip.entry(entry.ip.as_str()).or_insert((0, 0));
        agg.0 = agg.0.saturating_add(entry.up);
        agg.1 = agg.1.saturating_add(entry.down);
    }
    per_ip
}

/// Check every enabled quota for `ip` against the hourly series and ban the
/// IP when its total usage (`bytes` = upload + download) reaches the limit.
/// Failures propagate so the whole report fails (and is rolled back +
/// retried) instead of being logged and silently skipping the enforcement.
async fn enforce_quotas<C: ConnectionTrait>(
    conn: &C,
    ip: &str,
) -> Result<(), sea_orm::DbErr> {
    let quotas = traffic_quota::Entity::find()
        .filter(traffic_quota::Column::Ip.eq(ip))
        .filter(traffic_quota::Column::Enabled.eq(true))
        .all(conn)
        .await?;
    for quota in quotas {
        let current = sum_hourly_window(conn, ip, &quota.period_type).await?;
        if current >= quota.limit_bytes {
            ban_ip_for_quota(conn, ip, current, &quota).await?;
        }
    }
    Ok(())
}

/// Mark the whitelist rows for `ip` banned instead of deleting them: the IP
/// reservation and hostname binding survive, and the row is simply excluded
/// from the exported whitelist until the period rolls over (auto) or an
/// admin unbans it. Audits the ban transition. The ban write propagates its
/// errors: a report whose ban could not be persisted must fail so it is
/// retried, not silently recorded as enforced.
async fn ban_ip_for_quota<C: ConnectionTrait>(
    conn: &C,
    ip: &str,
    current: i64,
    quota: &traffic_quota::Model,
) -> Result<(), sea_orm::DbErr> {
    let now = Local::now().fixed_offset();
    let result = ip_whitelist::Entity::update_many()
        .col_expr(ip_whitelist::Column::Banned, Expr::value(true))
        .col_expr(ip_whitelist::Column::BannedAt, Expr::value(Some(now)))
        .filter(ip_whitelist::Column::Ip.eq(ip))
        .filter(ip_whitelist::Column::Banned.eq(false))
        .exec(conn).await?;
    if result.rows_affected > 0 {
        tracing::warn!(
            "Blocked IP {} (quota exceeded: {} >= {}, period={})",
            ip,
            current,
            quota.limit_bytes,
            quota.period_type
        );
        record_audit(
            conn,
            "quota_ban",
            ip,
            None,
            format!(
                "用量 {} 字节 ≥ 限额 {} 字节（{}），已封禁",
                current, quota.limit_bytes, quota.period_type
            ),
        )
        .await;
    }
    // A zero row count means the IP was already banned: no transition to record.
    Ok(())
}

/// Periodic sweeper: lifts a quota ban once every enabled quota for that IP is
/// under its limit again — normally because the period rolled over (usage
/// restarts at 0 under the new period key) or the quota was deleted/raised.
pub fn spawn_auto_unban(db: crate::db::Db) {
    tokio::spawn(async move {
        let retention_days: i64 = std::env::var("TRAFFIC_RETENTION_DAYS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(180);
        let audit_retention_days: i64 = std::env::var("AUDIT_RETENTION_DAYS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(90);
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            if let Err(e) = auto_unban_once(db.orm_db()).await {
                tracing::error!("auto-unban sweep failed: {}", e);
            }
            if let Err(e) = prune_usage(db.orm_db(), retention_days).await {
                tracing::error!("traffic usage prune failed: {}", e);
            }
            if let Err(e) = prune_audit(db.orm_db(), audit_retention_days).await {
                tracing::error!("audit log prune failed: {}", e);
            }
        }
    });
}

/// Drop usage rows older than the retention window (default 180 days).
async fn prune_usage(
    conn: &sea_orm::DatabaseConnection,
    days: i64,
) -> Result<(), sea_orm::DbErr> {
    use sea_orm::{ConnectionTrait, Statement};
    let cutoff = (Local::now() - chrono::Duration::days(days))
        .format("%Y-%m-%dT%H")
        .to_string();
    let result = conn
        .execute(Statement::from_string(
            conn.get_database_backend(),
            format!("DELETE FROM traffic_usage WHERE period_key < '{}'", cutoff),
        ))
        .await?;
    if result.rows_affected() > 0 {
        tracing::info!(
            "Pruned {} traffic_usage rows older than {} days (cutoff {})",
            result.rows_affected(),
            days,
            cutoff
        );
    }
    Ok(())
}

/// Drop audit events older than the retention window (default 90 days).
/// julianday() normalizes the RFC3339 timestamps (mixed 'T'/space and
/// timezone offsets) that plain string comparison would misorder.
async fn prune_audit(
    conn: &sea_orm::DatabaseConnection,
    days: i64,
) -> Result<(), sea_orm::DbErr> {
    use sea_orm::{ConnectionTrait, Statement};
    let result = conn
        .execute(Statement::from_string(
            conn.get_database_backend(),
            format!(
                "DELETE FROM admin_audit_log WHERE julianday(created_at) <= julianday('now', '-{} days')",
                days
            ),
        ))
        .await?;
    if result.rows_affected() > 0 {
        tracing::info!(
            "Pruned {} audit events older than {} days",
            result.rows_affected(),
            days
        );
    }
    Ok(())
}

async fn auto_unban_once(conn: &sea_orm::DatabaseConnection) -> Result<(), sea_orm::DbErr> {
    let banned_rows = ip_whitelist::Entity::find()
        .filter(ip_whitelist::Column::Banned.eq(true))
        .all(conn).await?;
    let mut ips: Vec<String> = banned_rows.iter().map(|r| r.ip.clone()).collect();
    ips.sort();
    ips.dedup();

    for ip in ips {
        let quotas = traffic_quota::Entity::find()
            .filter(traffic_quota::Column::Ip.eq(&ip))
            .filter(traffic_quota::Column::Enabled.eq(true))
            .all(conn).await?;

        let mut still_over: Option<(i64, i64, String)> = None;
        let mut per_quota = Vec::new();
        for q in &quotas {
            let used = sum_hourly_window(conn, &ip, &q.period_type).await?;
            if used >= q.limit_bytes {
                still_over = Some((used, q.limit_bytes, q.period_type.clone()));
                break;
            }
            per_quota.push(format!("{} 期已用 {}/{}", q.period_type, used, q.limit_bytes));
        }
        if still_over.is_some() {
            continue;
        }

        use sea_orm::sea_query::Expr;
        let result = ip_whitelist::Entity::update_many()
            .col_expr(ip_whitelist::Column::Banned, Expr::value(false))
            .col_expr(ip_whitelist::Column::BannedAt, Expr::value(None::<chrono::DateTime<chrono::FixedOffset>>))
            .filter(ip_whitelist::Column::Ip.eq(&ip))
            .filter(ip_whitelist::Column::Banned.eq(true))
            .exec(conn).await?;
        if result.rows_affected > 0 {
            let detail = if quotas.is_empty() {
                "配额已删除，自动解禁".to_string()
            } else {
                format!("用量回到限额内（{}），自动解禁", per_quota.join("；"))
            };
            tracing::info!("Auto-unbanned IP {}", ip);
            record_audit(conn, "quota_auto_unban", &ip, None, detail).await;
        }
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct UnbanRequest {
    pub ip: String,
}

/// Lift a quota ban on `ip` and reset its usage counters (delete the rows):
/// with usage still at/above the limit the next report delta would re-ban
/// within seconds, so "手动解禁即可继续使用" requires restarting the count
/// for this IP. Returns whether a banned row was actually lifted.
async fn unban_and_reset_usage(
    conn: &sea_orm::DatabaseConnection,
    ip: &str,
) -> Result<bool, sea_orm::DbErr> {
    let result = ip_whitelist::Entity::update_many()
        .col_expr(ip_whitelist::Column::Banned, sea_orm::sea_query::Expr::value(false))
        .col_expr(
            ip_whitelist::Column::BannedAt,
            sea_orm::sea_query::Expr::value(None::<chrono::DateTime<chrono::FixedOffset>>),
        )
        .filter(ip_whitelist::Column::Ip.eq(ip))
        .filter(ip_whitelist::Column::Banned.eq(true))
        .exec(conn)
        .await?;
    if result.rows_affected == 0 {
        return Ok(false);
    }
    traffic_usage::Entity::delete_many()
        .filter(traffic_usage::Column::Ip.eq(ip))
        .exec(conn)
        .await?;
    Ok(true)
}

pub async fn handle_manual_unban(
    Extension(state): Extension<AdminState>,
    Json(req): Json<UnbanRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if req.ip.parse::<std::net::IpAddr>().is_err() {
        return Err((StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "invalid ip"}))));
    }
    let db_conn = state.db.orm_db();

    match unban_and_reset_usage(db_conn, &req.ip).await {
        Ok(true) => {}
        Ok(false) => {
            return Err((StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "该 IP 未处于封禁状态"}))));
        }
        Err(e) => {
            return Err((StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": e.to_string()}))));
        }
    }

    record_audit(
        db_conn,
        "quota_manual_unban",
        &req.ip,
        Some(state.admin_username.clone()),
        "手动解禁，并重置该 IP 的流量用量计数".to_string(),
    ).await;
    Ok(Json(serde_json::json!({"ok": true})))
}

pub async fn handle_list_audit(
    Extension(state): Extension<AdminState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    use sea_orm::QuerySelect as _;
    let db_conn = state.db.orm_db();
    let events = admin_audit_log::Entity::find()
        .order_by_desc(admin_audit_log::Column::Id)
        .limit(200)
        .all(db_conn).await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": e.to_string()}))))?;
    Ok(Json(serde_json::json!({"events": events})))
}

#[derive(Deserialize)]
pub struct SetQuotaRequest {
    pub ip: String,
    pub period_type: String,
    pub limit_bytes: i64,
    pub enabled: Option<bool>,
}

#[derive(Deserialize)]
pub struct DeleteQuotaRequest {
    pub id: i32,
}

pub async fn handle_list_quotas(
    Extension(state): Extension<AdminState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let db_conn = state.db.orm_db();
    let quotas = traffic_quota::Entity::find().all(db_conn).await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": e.to_string()}))))?;
    // One `now` for the whole response: the usage window, the period bounds
    // and server_time all derive from the same instant, so `period_end` minus
    // `server_time` is a coherent "time until reset" that ignores client
    // clock skew.
    let now = Local::now();
    // Attach the whitelist comment/hostname so the quota view can show whose
    // device each IP is, same as the usage view does.
    let ips: Vec<String> = quotas.iter().map(|q| q.ip.clone()).collect();
    let labels = whitelist_labels(db_conn, ips.clone()).await;
    // Real ban facts per IP, from the same whitelist rows the enforcement
    // writes (see `banned_states`).
    let bans = banned_states(db_conn, ips).await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": e.to_string()}))))?;
    let mut entries: Vec<serde_json::Value> = Vec::with_capacity(quotas.len());
    for q in quotas {
        let (comment, hostname) = labels
            .get(&q.ip)
            .map(|(c, h)| (c.clone(), h.clone()))
            .unwrap_or((None, None));
        // The enforcement's own query at the shared `now`: `used_bytes >=
        // limit_bytes` here means exactly "the next report or sweep would
        // ban (or keep) this IP". An IP without any hourly rows sums to 0,
        // and a DB failure fails the whole request rather than understating
        // usage on some rows.
        let (start_key, end_key) = period_window_at(&q.period_type, now);
        let used = sum_hourly_window_keys(db_conn, &q.ip, &start_key, &end_key).await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": e.to_string()}))))?;
        let (start, end) = period_bounds_at(&q.period_type, now);
        // `bans` only holds banned IPs; a banned row may legitimately carry
        // no banned_at timestamp.
        let banned = bans.contains_key(&q.ip);
        let banned_at = bans.get(&q.ip).and_then(|t| *t);
        let mut entry = serde_json::to_value(&q).unwrap_or_default();
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("comment".to_string(), serde_json::json!(comment));
            obj.insert("hostname".to_string(), serde_json::json!(hostname));
            obj.insert("used_bytes".to_string(), serde_json::json!(used));
            obj.insert("period_start".to_string(), serde_json::json!(rfc3339_secs(start)));
            obj.insert("period_end".to_string(), serde_json::json!(rfc3339_secs(end)));
            obj.insert("banned".to_string(), serde_json::json!(banned));
            obj.insert("banned_at".to_string(), serde_json::json!(banned_at.map(rfc3339_secs)));
        }
        entries.push(entry);
    }
    Ok(Json(serde_json::json!({
        "quotas": entries,
        "server_time": rfc3339_secs(now),
    })))
}

pub async fn handle_set_quota(
    Extension(state): Extension<AdminState>,
    Json(req): Json<SetQuotaRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match req.period_type.as_str() {
        "hour" | "day" | "week" | "month" => {},
        _ => return Err((StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "period_type must be one of: hour, day, week, month"})))),
    }
    let db_conn = state.db.orm_db();
    let existing = traffic_quota::Entity::find()
        .filter(traffic_quota::Column::Ip.eq(&req.ip))
        .filter(traffic_quota::Column::PeriodType.eq(&req.period_type))
        .one(db_conn).await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": e.to_string()}))))?;

    let enabled = req.enabled.unwrap_or(true);
    match existing {
        Some(row) => {
            let mut active: traffic_quota::ActiveModel = row.into();
            active.limit_bytes = Set(req.limit_bytes);
            active.enabled = Set(enabled);
            active.updated_at = Set(Local::now().fixed_offset());
            let _ = active.update(db_conn).await;
        }
        None => {
            let new_row = traffic_quota::ActiveModel {
                ip: Set(req.ip.clone()),
                period_type: Set(req.period_type.clone()),
                limit_bytes: Set(req.limit_bytes),
                enabled: Set(enabled),
                created_at: Set(Local::now().fixed_offset()),
                updated_at: Set(Local::now().fixed_offset()),
                ..Default::default()
            };
            let _ = new_row.insert(db_conn).await;
        }
    }
    Ok(Json(serde_json::json!({"ok": true})))
}

pub async fn handle_delete_quota(
    Extension(state): Extension<AdminState>,
    Json(req): Json<DeleteQuotaRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let db_conn = state.db.orm_db();
    let _ = traffic_quota::Entity::delete_by_id(req.id).exec(db_conn).await;
    Ok(Json(serde_json::json!({"ok": true})))
}

#[derive(Deserialize)]
pub struct UsageQuery {
    pub ip: Option<String>,
    /// hour keys 'YYYY-MM-DDTHH' (local time); defaults to last 24 hours
    pub start: Option<String>,
    pub end: Option<String>,
}

fn valid_hour_key(k: &str) -> bool {
    // 'YYYY-MM-DDTHH': 10 chars of date, literal 'T', 2-digit hour. chrono's
    // parser rejects an hour-only time component, so validate manually.
    let b = k.as_bytes();
    if k.len() != 13 || b[10] != b'T' || !b[11].is_ascii_digit() || !b[12].is_ascii_digit() {
        return false;
    }
    let date_ok = chrono::NaiveDate::parse_from_str(&k[..10], "%Y-%m-%d").is_ok();
    let hour: u32 = k[11..13].parse().unwrap_or(99);
    date_ok && hour < 24
}

#[derive(sea_orm::FromQueryResult)]
struct UsageAgg {
    ip: String,
    /// SUM(bytes) = SUM(upload_bytes) + SUM(download_bytes)
    total: i64,
    upload_total: i64,
    download_total: i64,
    last_key: String,
}

/// Whitelist comment/hostname labels keyed by IP, shared by the usage and
/// quota views so each can show whose device an IP is. Duplicate whitelist
/// rows per IP may exist; prefer a non-empty comment, then hostname.
/// Whitelist lookup failures degrade to empty labels (both callers only
/// enrich display fields).
async fn whitelist_labels(
    db_conn: &sea_orm::DatabaseConnection,
    ips: Vec<String>,
) -> HashMap<String, (Option<String>, Option<String>)> {
    let mut labels: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
    if ips.is_empty() {
        return labels;
    }
    let wl_rows = ip_whitelist::Entity::find()
        .filter(ip_whitelist::Column::Ip.is_in(ips))
        .all(db_conn)
        .await
        .unwrap_or_default();
    for w in wl_rows {
        let e = labels.entry(w.ip).or_insert((None, None));
        if e.0.is_none() && w.comment.as_deref().map_or(false, |c| !c.is_empty()) {
            e.0 = w.comment;
        }
        if e.1.is_none() && w.hostname.as_deref().map_or(false, |h| !h.is_empty()) {
            e.1 = w.hostname;
        }
    }
    labels
}

/// Real ban facts (banned / banned_at) keyed by IP, read from the same
/// ip_whitelist rows the enforcement writes — the quota list reports what
/// actually happened, not what the usage numbers would imply. An IP is
/// banned iff any of its (possibly duplicate) whitelist rows is banned;
/// among those rows the latest banned_at wins. Unlike `whitelist_labels`
/// this propagates errors: silently answering "not banned" on a failed
/// lookup would misstate a security-relevant fact.
async fn banned_states(
    db_conn: &sea_orm::DatabaseConnection,
    ips: Vec<String>,
) -> Result<HashMap<String, Option<DateTime<chrono::FixedOffset>>>, sea_orm::DbErr> {
    let mut states: HashMap<String, Option<DateTime<chrono::FixedOffset>>> = HashMap::new();
    if ips.is_empty() {
        return Ok(states);
    }
    let wl_rows = ip_whitelist::Entity::find()
        .filter(ip_whitelist::Column::Ip.is_in(ips))
        .filter(ip_whitelist::Column::Banned.eq(true))
        .all(db_conn)
        .await?;
    for w in wl_rows {
        let e = states.entry(w.ip).or_insert(None);
        // Duplicate whitelist rows: keep the latest ban transition and never
        // downgrade a known timestamp back to null.
        if w.banned_at.map_or(false, |t| e.map_or(true, |cur| t > cur)) {
            *e = w.banned_at;
        }
    }
    Ok(states)
}

/// Per-IP usage totals over an arbitrary [start, end] window of hours.
pub async fn handle_list_usage(
    Extension(state): Extension<AdminState>,
    Query(q): Query<UsageQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    use sea_orm::{ConnectionTrait, FromQueryResult as _, Statement};

    let now_key = Local::now().format("%Y-%m-%dT%H").to_string();
    let end = match q.end.as_deref() {
        Some(k) if valid_hour_key(k) => k.to_string(),
        Some(_) => {
            return Err((StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "end must be an hour key like 2026-09-28T14"}))));
        }
        None => now_key.clone(),
    };
    let start = match q.start.as_deref() {
        Some(k) if valid_hour_key(k) => k.to_string(),
        Some(_) => {
            return Err((StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "start must be an hour key like 2026-09-28T14"}))));
        }
        // default window: last 24 hours
        None => {
            let end_dt = chrono::NaiveDate::parse_from_str(&end[..10], "%Y-%m-%d")
                .ok()
                .and_then(|d| {
                    d.and_hms_opt(end[11..13].parse::<u32>().unwrap_or(0), 0, 0)
                })
                .unwrap_or_else(|| chrono::Local::now().naive_local());
            (end_dt - chrono::Duration::hours(23))
                .format("%Y-%m-%dT%H")
                .to_string()
        }
    };

    let ip_filter = match q.ip.as_deref() {
        Some(ip) if ip.parse::<std::net::IpAddr>().is_ok() => format!("AND ip = '{}'", ip),
        Some(_) => {
            return Err((StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "invalid ip"}))));
        }
        None => String::new(),
    };

    let db_conn = state.db.orm_db();
    let stmt = Statement::from_string(
        db_conn.get_database_backend(),
        format!(
            "SELECT ip, SUM(bytes) AS total, SUM(upload_bytes) AS upload_total, \
             SUM(download_bytes) AS download_total, MAX(period_key) AS last_key \
             FROM traffic_usage \
             WHERE period_type = 'hour' AND period_key >= '{}' AND period_key <= '{}' {} \
             GROUP BY ip",
            start, end, ip_filter
        ),
    );
    let results = db_conn
        .query_all(stmt)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": e.to_string()}))))?;
    let mut rows: Vec<UsageAgg> = results
        .iter()
        .map(|r| UsageAgg::from_query_result(r, ""))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": e.to_string()}))))?;
    // Ascending numeric IP order; unparseable entries sort last.
    rows.sort_by(|a, b| {
        let ka = a.ip.parse::<std::net::Ipv4Addr>().map(u32::from).unwrap_or(u32::MAX);
        let kb = b.ip.parse::<std::net::Ipv4Addr>().map(u32::from).unwrap_or(u32::MAX);
        ka.cmp(&kb).then_with(|| a.ip.cmp(&b.ip))
    });

    // Attach the whitelist comment/hostname so the usage view can show whose
    // device each IP is (see `whitelist_labels`).
    let labels = whitelist_labels(db_conn, rows.iter().map(|r| r.ip.clone()).collect()).await;

    Ok(Json(serde_json::json!({
        "start": start,
        "end": end,
        "usage": rows.into_iter().map(|r| {
            let (comment, hostname) = match labels.get(&r.ip) {
                Some((c, h)) => (c.clone(), h.clone()),
                None => (None, None),
            };
            serde_json::json!({
                "ip": r.ip,
                "bytes": r.total,
                "upload_bytes": r.upload_total,
                "download_bytes": r.download_total,
                "last_key": r.last_key,
                "comment": comment,
                "hostname": hostname,
            })
        }).collect::<Vec<_>>(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_hour_key() {
        assert!(valid_hour_key("2026-09-28T00"));
        assert!(valid_hour_key("2026-09-28T23"));
        assert!(!valid_hour_key("2026-09-28T24"));
        assert!(!valid_hour_key("2026-9-28T00"));
        assert!(!valid_hour_key("2026-09-28T0"));
        assert!(!valid_hour_key("2026-09-28"));
        assert!(!valid_hour_key("2026-09-28T00:00"));
        assert!(!valid_hour_key("garbage"));
    }

    #[test]
    fn test_period_window() {
        use chrono::Datelike as _;
        for p in ["hour", "day", "week", "month", "other"] {
            let (s, e) = period_window(p);
            assert!(valid_hour_key(&s) && valid_hour_key(&e), "{}: {} {}", p, s, e);
            assert!(s <= e, "{}: start {} after end {}", p, s, e);
        }
        // day window starts at T00 of today
        let (s, _) = period_window("day");
        assert!(s.ends_with("T00"), "day start: {}", s);
        // week window starts on Monday
        let now = Local::now();
        let (s, _) = period_window("week");
        let monday = now.date_naive() - chrono::Duration::days(now.weekday().num_days_from_monday() as i64);
        assert!(s.starts_with(&monday.format("%Y-%m-%d").to_string()), "week start: {}", s);
        // month window starts on the 1st
        let (s, _) = period_window("month");
        assert!(s.ends_with("-01T00"), "month start: {}", s);
    }

    /// Fixed calendar instants (independent of the machine's current date)
    /// pin down every period boundary: week starts, month/year rollover,
    /// leap-year February, and the exact-boundary cases.
    #[test]
    fn test_period_bounds_at_fixed_instants() {
        use chrono::TimeZone as _;

        // 2026-12-14 is a Monday; 2026-12-17 is a Thursday.
        let monday_midnight = Local.with_ymd_and_hms(2026, 12, 14, 0, 0, 0).unwrap();
        let sunday_night = Local.with_ymd_and_hms(2026, 12, 13, 23, 59, 59).unwrap();
        let month_start = Local.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        let year_end_night = Local.with_ymd_and_hms(2026, 12, 31, 23, 59, 59).unwrap();
        let leap_feb_day = Local.with_ymd_and_hms(2028, 2, 29, 12, 34, 56).unwrap();
        let leap_feb_mid = Local.with_ymd_and_hms(2028, 2, 10, 0, 30, 0).unwrap();
        let thursday_evening = Local.with_ymd_and_hms(2026, 12, 17, 20, 36, 41).unwrap();

        // Invariants at every instant and for every period type (including
        // the unknown-type day fallback): start <= now < end, end is exactly
        // the next period's start, and the summed keys agree with the bounds.
        for now in [
            monday_midnight,
            sunday_night,
            month_start,
            year_end_night,
            leap_feb_day,
            leap_feb_mid,
            thursday_evening,
        ] {
            for pt in ["hour", "day", "week", "month", "other"] {
                let (start, end) = period_bounds_at(pt, now);
                assert!(start <= now, "{} @ {}: start {} after now", pt, now, start);
                assert!(now < end, "{} @ {}: end {} not after now", pt, now, end);
                let (next_start, _) = period_bounds_at(pt, end);
                assert_eq!(next_start, end, "{} @ {}: end {} is not the next period start", pt, now, end);
                let (start_key, now_key) = period_window_at(pt, now);
                assert_eq!(start_key, start.format("%Y-%m-%dT%H").to_string(), "{} @ {}", pt, now);
                assert_eq!(now_key, now.format("%Y-%m-%dT%H").to_string(), "{} @ {}", pt, now);
            }
        }

        // hour floors to the current clock hour
        let (s, e) = period_bounds_at("hour", thursday_evening);
        assert_eq!(s, Local.with_ymd_and_hms(2026, 12, 17, 20, 0, 0).unwrap());
        assert_eq!(e, Local.with_ymd_and_hms(2026, 12, 17, 21, 0, 0).unwrap());

        // day = calendar day; exact midnight belongs to the new day
        let (s, e) = period_bounds_at("day", sunday_night);
        assert_eq!(s, Local.with_ymd_and_hms(2026, 12, 13, 0, 0, 0).unwrap());
        assert_eq!(e, monday_midnight);
        let (s, e) = period_bounds_at("day", monday_midnight);
        assert_eq!(s, monday_midnight);
        assert_eq!(e, Local.with_ymd_and_hms(2026, 12, 15, 0, 0, 0).unwrap());

        // week = Monday 00:00 .. next Monday 00:00; a Sunday belongs to the
        // previous Monday, and Monday midnight starts a fresh week
        let (s, e) = period_bounds_at("week", thursday_evening);
        assert_eq!(s, monday_midnight);
        assert_eq!(e, Local.with_ymd_and_hms(2026, 12, 21, 0, 0, 0).unwrap());
        let (s, e) = period_bounds_at("week", sunday_night);
        assert_eq!(s, Local.with_ymd_and_hms(2026, 12, 7, 0, 0, 0).unwrap());
        assert_eq!(e, monday_midnight);
        let (s, _) = period_bounds_at("week", monday_midnight);
        assert_eq!(s, monday_midnight);

        // month = 1st 00:00 .. next 1st 00:00, across year rollover and
        // leap-year February (29 days)
        let (s, e) = period_bounds_at("month", year_end_night);
        assert_eq!(s, month_start);
        assert_eq!(e, Local.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap());
        let (s, e) = period_bounds_at("month", leap_feb_mid);
        assert_eq!(s, Local.with_ymd_and_hms(2028, 2, 1, 0, 0, 0).unwrap());
        assert_eq!(e, Local.with_ymd_and_hms(2028, 3, 1, 0, 0, 0).unwrap());
        let (s, e) = period_bounds_at("day", leap_feb_day);
        assert_eq!(s, Local.with_ymd_and_hms(2028, 2, 29, 0, 0, 0).unwrap());
        assert_eq!(e, Local.with_ymd_and_hms(2028, 3, 1, 0, 0, 0).unwrap());

        // unknown period types fall back to day, same as period_window
        let (s1, e1) = period_bounds_at("other", thursday_evening);
        let (s2, e2) = period_bounds_at("day", thursday_evening);
        assert_eq!((s1, e1), (s2, e2));
    }

    /// The [start_key, end_key] range is inclusive on both ends: rows at
    /// exactly start and exactly end count, one key before start and one key
    /// after end do not.
    #[tokio::test]
    async fn test_sum_hourly_window_keys_boundaries() {
        let db = Db::memory_db().await;
        let rows = [
            ("2026-12-15T17", 10i64),    // before start: excluded
            ("2026-12-15T18", 100),      // == start: included
            ("2026-12-15T20", 1000),     // == end: included
            ("2026-12-15T21", 10000),    // after end: excluded
        ];
        for (key, bytes) in rows {
            traffic_usage::ActiveModel {
                ip: Set("10.0.0.5".to_string()),
                period_type: Set("hour".to_string()),
                period_key: Set(key.to_string()),
                bytes: Set(bytes),
                upload_bytes: Set(bytes / 2),
                download_bytes: Set(bytes - bytes / 2),
                updated_at: Set(chrono::Local::now().fixed_offset()),
                ..Default::default()
            }
            .insert(db.orm_db())
            .await
            .unwrap();
        }
        let sum = sum_hourly_window_keys(db.orm_db(), "10.0.0.5", "2026-12-15T18", "2026-12-15T20")
            .await
            .unwrap();
        assert_eq!(sum, 1100, "only the ==start and ==end rows may count");
        // a different IP sums to nothing
        let sum = sum_hourly_window_keys(db.orm_db(), "10.0.0.6", "2026-12-15T18", "2026-12-15T20")
            .await
            .unwrap();
        assert_eq!(sum, 0);
        // a degenerate single-hour window (start == end) still counts that hour
        let sum = sum_hourly_window_keys(db.orm_db(), "10.0.0.5", "2026-12-15T20", "2026-12-15T20")
            .await
            .unwrap();
        assert_eq!(sum, 1000);
    }

    #[test]
    fn test_period_key_formats() {
        let now = chrono::Local::now();
        let hour = current_period_key("hour");
        assert!(hour.starts_with(&now.format("%Y-%m-%dT%H").to_string()[..10]));
        assert!(hour.len() == 13); // YYYY-MM-DDTHH

        let day = current_period_key("day");
        assert_eq!(day.len(), 10); // YYYY-MM-DD

        let week = current_period_key("week");
        assert!(week.contains("-W")); // YYYY-WNN

        let month = current_period_key("month");
        assert_eq!(month.len(), 7); // YYYY-MM

        // fallback
        let unknown = current_period_key("year");
        assert_eq!(unknown.len(), 10); // falls back to day format
    }

    // ---- usage reporting / quota tests (in-memory SQLite) ----

    use crate::db::Db;
    use crate::restful::admin::peers::ReportedPeer;
    use sea_orm::Set;

    fn report(reporter: Option<&str>, usage: Vec<ReportedUsage>) -> ReportPeersRequest {
        ReportPeersRequest {
            reporter: reporter.map(|s| s.to_string()),
            peers: vec![],
            usage,
        }
    }

    fn entry(ip: &str, up: u64, down: u64) -> ReportedUsage {
        ReportedUsage {
            ip: ip.to_string(),
            up,
            down,
        }
    }

    async fn register_agent(db: &Db, virtual_ip: &str) {
        let now = chrono::Utc::now().fixed_offset();
        // description / last_sync_at are declared `.null()` in the agent_nodes
        // migration, but sea-query renders `NOT NULL NULL` (NOT_NULL bit stays
        // set), which SQLite enforces as NOT NULL — so always write values.
        crate::db::entity::agent_node::ActiveModel {
            name: Set("test-agent".to_string()),
            virtual_ip: Set(virtual_ip.to_string()),
            description: Set(Some("test agent".to_string())),
            last_sync_at: Set(Some(now)),
            last_sync_status: Set("unknown".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.orm_db())
        .await
        .unwrap();
    }

    async fn insert_whitelist(db: &Db, ip: &str) {
        // comment suffers the same NOT NULL NULL rendering quirk.
        crate::db::entity::ip_whitelist::ActiveModel {
            ip: Set(ip.to_string()),
            comment: Set(Some(format!("comment-{}", ip))),
            hostname: Set(None),
            network_secret_id: Set(None),
            created_by: Set("admin".to_string()),
            created_at: Set(chrono::Local::now().fixed_offset()),
            banned: Set(false),
            banned_at: Set(None),
            ..Default::default()
        }
        .insert(db.orm_db())
        .await
        .unwrap();
    }

    async fn set_quota(db: &Db, ip: &str, period_type: &str, limit_bytes: i64) {
        let now = chrono::Local::now().fixed_offset();
        traffic_quota::ActiveModel {
            ip: Set(ip.to_string()),
            period_type: Set(period_type.to_string()),
            limit_bytes: Set(limit_bytes),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.orm_db())
        .await
        .unwrap();
    }

    async fn whitelist_row(db: &Db, ip: &str) -> Option<crate::db::entity::ip_whitelist::Model> {
        ip_whitelist::Entity::find()
            .filter(ip_whitelist::Column::Ip.eq(ip))
            .one(db.orm_db())
            .await
            .unwrap()
    }

    /// Sum the IP's hour rows as (bytes, upload, download) — robust if the
    /// test happens to cross an hour boundary between two reports.
    async fn hour_totals(db: &Db, ip: &str) -> (i64, i64, i64) {
        traffic_usage::Entity::find()
            .filter(traffic_usage::Column::Ip.eq(ip))
            .filter(traffic_usage::Column::PeriodType.eq("hour"))
            .all(db.orm_db())
            .await
            .unwrap()
            .into_iter()
            .fold((0, 0, 0), |acc, r| {
                (acc.0 + r.bytes, acc.1 + r.upload_bytes, acc.2 + r.download_bytes)
            })
    }

    async fn usage_row_count(db: &Db) -> usize {
        traffic_usage::Entity::find()
            .all(db.orm_db())
            .await
            .unwrap()
            .len()
    }

    async fn audit_count(db: &Db, event: &str, ip: &str) -> usize {
        admin_audit_log::Entity::find()
            .filter(admin_audit_log::Column::Event.eq(event))
            .filter(admin_audit_log::Column::Ip.eq(ip))
            .all(db.orm_db())
            .await
            .unwrap()
            .len()
    }

    fn make_state(db: Db) -> AdminState {
        use std::sync::Arc;
        AdminState {
            client_mgr: Arc::new(crate::client_manager::ClientManager::new(db.clone(), None)),
            db,
            admin_username: "admin".to_string(),
            admin_password_hash: password_auth::generate_hash("test-password"),
            jwt_secret: Arc::new("test-jwt-secret".to_string()),
            peer_store: None,
            traffic_state: Some(Arc::new(TrafficState)),
            traffic_report_secret: Some("test-secret".to_string()),
        }
    }

    /// Remove a file-backed SQLite DB plus its WAL companions. Pooled
    /// connections close asynchronously after the process stops caring, so
    /// the `-wal`/`-shm` files can outlive `drop(db)`; stale ones from a
    /// crashed run must not leak into the next run.
    fn remove_db_files(path: &str) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{}-wal", path));
        let _ = std::fs::remove_file(format!("{}-shm", path));
    }

    /// POST the real report handler with a valid HMAC signature over `body`
    /// (secret "test-secret", as configured by `make_state`).
    async fn signed_report(
        state: AdminState,
        body: &str,
    ) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;

        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(b"test-secret").unwrap();
        mac.update(body.as_bytes());
        let sig: String = mac
            .finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "X-Report-Sig",
            axum::http::HeaderValue::from_str(&sig).unwrap(),
        );
        crate::restful::admin::peers::handle_report_peers(
            axum::Extension(state),
            headers,
            body.to_string(),
        )
        .await
    }

    #[test]
    fn test_aggregate_usage_filters_invalid_ips() {
        let usage = vec![
            entry("10.0.0.5", 100, 50),
            entry("10.0.0.5", 30, 20),   // duplicate IP in one report: summed
            entry("not-an-ip", 1, 1),
            entry("10.0.0.6/24", 1, 1), // CIDR form, not a host address
            entry("fd00::1", 1, 1),     // IPv6 is out of scope
        ];
        let per_ip = aggregate_usage(&usage);
        assert_eq!(per_ip.len(), 1);
        assert_eq!(per_ip.get("10.0.0.5").copied(), Some((130, 70)));
    }

    #[tokio::test]
    async fn test_usage_report_accumulates() {
        let db = Db::memory_db().await;
        // Register with the "/24"-suffixed form (as written in core.toml);
        // both reporter spellings below must match it after prefix-stripping.
        register_agent(&db, "10.0.0.2/24").await;

        // First incremental report; the reporter is formatted from an
        // Ipv4Inet and may carry the "/24" suffix.
        process_report(&db, &report(Some("10.0.0.2/24"), vec![entry("10.0.0.5", 100, 50)])).await.unwrap();

        // Second incremental report from the bare-IP form of the reporter;
        // also covers a duplicate entry and a second user IP.
        process_report(
            &db,
            &report(
                Some("10.0.0.2"),
                vec![
                    entry("10.0.0.5", 30, 20),
                    entry("10.0.0.5", 5, 5),
                    entry("10.0.0.6", 7, 3),
                ],
            ),
        )
        .await
        .unwrap();

        let (bytes, up, down) = hour_totals(&db, "10.0.0.5").await;
        assert_eq!((bytes, up, down), (210, 135, 75));
        assert_eq!(bytes, up + down, "bytes must stay upload + download");

        let (bytes, up, down) = hour_totals(&db, "10.0.0.6").await;
        assert_eq!((bytes, up, down), (10, 7, 3));
        assert_eq!(bytes, up + down);

        // Old-style body (peers with rx/tx, no usage): the tunnel-byte
        // accounting is gone, so it must not create any usage rows.
        let old_req = ReportPeersRequest {
            reporter: Some("10.0.0.2".to_string()),
            peers: vec![ReportedPeer {
                peer_id: 7,
                ip: Some("10.0.0.7".to_string()),
                hostname: None,
                rx_bytes: Some(1000),
                tx_bytes: Some(2000),
            }],
            usage: vec![],
        };
        let before = usage_row_count(&db).await;
        process_report(&db, &old_req).await.unwrap();
        assert_eq!(usage_row_count(&db).await, before);
    }

    #[tokio::test]
    async fn test_usage_report_rejects_bad_sources() {
        let db = Db::memory_db().await;

        // No reporter at all.
        process_report(&db, &report(None, vec![entry("10.0.0.5", 100, 50)])).await.unwrap();
        // Reporter is not a registered agent node — this is what a user node
        // (or the admin's own core) with accounting enabled would send.
        process_report(&db, &report(Some("10.0.0.9/24"), vec![entry("10.0.0.5", 100, 50)])).await.unwrap();
        assert_eq!(usage_row_count(&db).await, 0);

        // Registered agent: invalid-IP entries are dropped, valid ones land.
        register_agent(&db, "10.0.0.2").await;
        process_report(
            &db,
            &report(
                Some("10.0.0.2"),
                vec![
                    entry("not-an-ip", 100, 100),
                    entry("10.0.0.5/24", 100, 100),
                    entry("fd00::1", 100, 100),
                    entry("10.0.0.5", 10, 5),
                ],
            ),
        )
        .await
        .unwrap();
        assert_eq!(usage_row_count(&db).await, 1);
        let (bytes, up, down) = hour_totals(&db, "10.0.0.5").await;
        assert_eq!((bytes, up, down), (15, 10, 5));
    }

    #[tokio::test]
    async fn test_quota_ban_and_audit() {
        let db = Db::memory_db().await;
        register_agent(&db, "10.0.0.2").await;
        insert_whitelist(&db, "10.0.0.5").await;
        set_quota(&db, "10.0.0.5", "day", 1000).await;

        // 900 total (600 up + 300 down): under the limit, not banned.
        process_report(&db, &report(Some("10.0.0.2"), vec![entry("10.0.0.5", 600, 300)])).await.unwrap();
        let wl = whitelist_row(&db, "10.0.0.5").await.unwrap();
        assert!(!wl.banned);
        assert_eq!(audit_count(&db, "quota_ban", "10.0.0.5").await, 0);

        // +150 => 1050 >= 1000: banned and audited.
        process_report(&db, &report(Some("10.0.0.2"), vec![entry("10.0.0.5", 100, 50)])).await.unwrap();
        let wl = whitelist_row(&db, "10.0.0.5").await.unwrap();
        assert!(wl.banned);
        assert!(wl.banned_at.is_some());
        assert_eq!(audit_count(&db, "quota_ban", "10.0.0.5").await, 1);

        // Further reports while already banned do not re-audit.
        process_report(&db, &report(Some("10.0.0.2"), vec![entry("10.0.0.5", 1, 1)])).await.unwrap();
        assert_eq!(audit_count(&db, "quota_ban", "10.0.0.5").await, 1);
    }

    #[tokio::test]
    async fn test_manual_unban_resets_and_auto_unban() {
        let db = Db::memory_db().await;
        register_agent(&db, "10.0.0.2").await;
        insert_whitelist(&db, "10.0.0.5").await;
        set_quota(&db, "10.0.0.5", "day", 100).await;

        // Over the limit -> banned.
        process_report(&db, &report(Some("10.0.0.2"), vec![entry("10.0.0.5", 80, 40)])).await.unwrap();
        let wl = whitelist_row(&db, "10.0.0.5").await.unwrap();
        assert!(wl.banned);

        // Unbanning an IP that is not banned is a no-op.
        assert!(!unban_and_reset_usage(db.orm_db(), "10.0.0.6").await.unwrap());

        // Manual unban lifts the ban and clears the usage rows.
        assert!(unban_and_reset_usage(db.orm_db(), "10.0.0.5").await.unwrap());
        let wl = whitelist_row(&db, "10.0.0.5").await.unwrap();
        assert!(!wl.banned);
        assert!(wl.banned_at.is_none());
        assert_eq!(hour_totals(&db, "10.0.0.5").await, (0, 0, 0));

        // Ban again, then delete the quota: the auto-unban sweep lifts the
        // ban and audits it (behavior unchanged from before the rework).
        process_report(&db, &report(Some("10.0.0.2"), vec![entry("10.0.0.5", 60, 60)])).await.unwrap();
        let wl = whitelist_row(&db, "10.0.0.5").await.unwrap();
        assert!(wl.banned);
        traffic_quota::Entity::delete_many()
            .filter(traffic_quota::Column::Ip.eq("10.0.0.5"))
            .exec(db.orm_db())
            .await
            .unwrap();
        auto_unban_once(db.orm_db()).await.unwrap();
        let wl = whitelist_row(&db, "10.0.0.5").await.unwrap();
        assert!(!wl.banned);
        assert_eq!(audit_count(&db, "quota_auto_unban", "10.0.0.5").await, 1);
    }

    #[tokio::test]
    async fn test_handle_list_usage_response() {
        let db = Db::memory_db().await;
        register_agent(&db, "10.0.0.2").await;
        insert_whitelist(&db, "10.0.0.5").await;

        process_report(
            &db,
            &report(
                Some("10.0.0.2"),
                vec![entry("10.0.0.5", 100, 50), entry("10.0.10.9", 10, 0)],
            ),
        )
        .await
        .unwrap();

        // A row outside the default 24h window must not be aggregated.
        traffic_usage::ActiveModel {
            ip: Set("10.0.0.5".to_string()),
            period_type: Set("hour".to_string()),
            period_key: Set("2020-01-01T00".to_string()),
            bytes: Set(999),
            upload_bytes: Set(500),
            download_bytes: Set(499),
            updated_at: Set(chrono::Local::now().fixed_offset()),
            ..Default::default()
        }
        .insert(db.orm_db())
        .await
        .unwrap();

        let state = make_state(db.clone());
        let resp = handle_list_usage(
            axum::Extension(state.clone()),
            axum::extract::Query(UsageQuery {
                ip: None,
                start: None,
                end: None,
            }),
        )
        .await
        .unwrap();
        let body = resp.0;

        let usage = body["usage"].as_array().unwrap();
        assert_eq!(usage.len(), 2, "unexpected rows: {:?}", usage);

        // Ascending numeric IP order.
        assert_eq!(usage[0]["ip"].as_str().unwrap(), "10.0.0.5");
        assert_eq!(usage[0]["bytes"].as_i64().unwrap(), 150);
        assert_eq!(usage[0]["upload_bytes"].as_i64().unwrap(), 100);
        assert_eq!(usage[0]["download_bytes"].as_i64().unwrap(), 50);
        assert_eq!(
            usage[0]["bytes"].as_i64().unwrap(),
            usage[0]["upload_bytes"].as_i64().unwrap() + usage[0]["download_bytes"].as_i64().unwrap()
        );
        // whitelist label is attached to the row
        assert_eq!(usage[0]["comment"].as_str().unwrap(), "comment-10.0.0.5");

        assert_eq!(usage[1]["ip"].as_str().unwrap(), "10.0.10.9");
        assert_eq!(usage[1]["bytes"].as_i64().unwrap(), 10);
        assert_eq!(usage[1]["upload_bytes"].as_i64().unwrap(), 10);
        assert_eq!(usage[1]["download_bytes"].as_i64().unwrap(), 0);

        // ip filter narrows the response to a single row.
        let resp2 = handle_list_usage(
            axum::Extension(state),
            axum::extract::Query(UsageQuery {
                ip: Some("10.0.0.5".to_string()),
                start: None,
                end: None,
            }),
        )
        .await
        .unwrap();
        let usage2 = resp2.0["usage"].as_array().unwrap();
        assert_eq!(usage2.len(), 1);
        assert_eq!(usage2[0]["ip"].as_str().unwrap(), "10.0.0.5");
    }

    /// Quota entries carry the whitelist comment/hostname labels next to the
    /// plain traffic_quota fields; IPs without a whitelist row get nulls.
    #[tokio::test]
    async fn test_handle_list_quotas_labels() {
        let db = Db::memory_db().await;
        insert_whitelist(&db, "10.0.0.5").await;
        // Second row for the same IP carrying only a hostname: the label
        // merge prefers a non-empty comment, then hostname, across duplicate
        // whitelist rows (same rule as the usage view).
        ip_whitelist::ActiveModel {
            ip: Set("10.0.0.5".to_string()),
            comment: Set(Some(String::new())),
            hostname: Set(Some("pc-5".to_string())),
            network_secret_id: Set(None),
            created_by: Set("admin".to_string()),
            created_at: Set(chrono::Local::now().fixed_offset()),
            ..Default::default()
        }
        .insert(db.orm_db())
        .await
        .unwrap();
        set_quota(&db, "10.0.0.5", "day", 1000).await;
        set_quota(&db, "10.0.0.6", "month", 2000).await; // no whitelist row

        let state = make_state(db.clone());
        let resp = handle_list_quotas(axum::Extension(state)).await.unwrap();
        let quotas = resp.0["quotas"].as_array().unwrap();
        assert_eq!(quotas.len(), 2, "unexpected rows: {:?}", quotas);

        let q5 = quotas
            .iter()
            .find(|q| q["ip"].as_str() == Some("10.0.0.5"))
            .unwrap();
        assert_eq!(q5["comment"].as_str().unwrap(), "comment-10.0.0.5");
        assert_eq!(q5["hostname"].as_str().unwrap(), "pc-5");
        // the traffic_quota fields stay intact alongside the new labels
        assert_eq!(q5["period_type"].as_str().unwrap(), "day");
        assert_eq!(q5["limit_bytes"].as_i64().unwrap(), 1000);
        assert_eq!(q5["enabled"].as_bool().unwrap(), true);
        assert!(q5["id"].as_i64().is_some());
        assert!(q5["created_at"].is_string());
        assert!(q5["updated_at"].is_string());

        let q6 = quotas
            .iter()
            .find(|q| q["ip"].as_str() == Some("10.0.0.6"))
            .unwrap();
        assert!(q6["comment"].is_null());
        assert!(q6["hostname"].is_null());
        assert_eq!(q6["period_type"].as_str().unwrap(), "month");
        assert_eq!(q6["limit_bytes"].as_i64().unwrap(), 2000);
    }

    /// The quota list reports each quota's usage so far in its current
    /// period — computed by the enforcement's own window query — plus the
    /// period bounds and server_time derived from one shared instant.
    #[tokio::test]
    async fn test_handle_list_quotas_usage_fields() {
        let db = Db::memory_db().await;
        register_agent(&db, "10.0.0.2").await;
        insert_whitelist(&db, "10.0.0.5").await;
        set_quota(&db, "10.0.0.5", "day", 1000).await;
        set_quota(&db, "10.0.0.5", "month", 2000).await;

        process_report(&db, &report(Some("10.0.0.2"), vec![entry("10.0.0.5", 600, 300)]))
            .await
            .unwrap();

        let state = make_state(db.clone());
        let resp = handle_list_quotas(axum::Extension(state)).await.unwrap();
        let body = resp.0;
        let quotas = body["quotas"].as_array().unwrap();
        assert_eq!(quotas.len(), 2, "unexpected rows: {:?}", quotas);

        let server_time =
            chrono::DateTime::parse_from_rfc3339(body["server_time"].as_str().unwrap()).unwrap();

        for pt in ["day", "month"] {
            let q = quotas
                .iter()
                .find(|q| q["ip"].as_str() == Some("10.0.0.5") && q["period_type"].as_str() == Some(pt))
                .unwrap();
            // usage equals what the report stored (both windows cover the
            // current hour), i.e. the enforcement's own sum
            assert_eq!(q["used_bytes"].as_i64().unwrap(), 900, "{}: used_bytes", pt);
            let (bytes, up, down) = hour_totals(&db, "10.0.0.5").await;
            assert_eq!(q["used_bytes"].as_i64().unwrap(), bytes);
            assert_eq!((bytes, up, down), (900, 600, 300));
            // one shared "now": period_start <= server_time < period_end
            let start = chrono::DateTime::parse_from_rfc3339(q["period_start"].as_str().unwrap()).unwrap();
            let end = chrono::DateTime::parse_from_rfc3339(q["period_end"].as_str().unwrap()).unwrap();
            assert!(start <= server_time, "{}: period_start {} after server_time {}", pt, start, server_time);
            assert!(server_time < end, "{}: period_end {} not after server_time {}", pt, end, server_time);
            // no ban happened: facts are false/null, not missing
            assert_eq!(q["banned"].as_bool().unwrap(), false, "{}: banned", pt);
            assert!(q["banned_at"].is_null(), "{}: banned_at", pt);
        }
    }

    /// banned / banned_at are the real whitelist facts: false/null under the
    /// limit; once a report crosses a limit the IP is banned and every quota
    /// row of that IP reports it, while used_bytes >= limit_bytes holds
    /// exactly on the over-limit quota.
    #[tokio::test]
    async fn test_handle_list_quotas_ban_facts() {
        let db = Db::memory_db().await;
        register_agent(&db, "10.0.0.2").await;
        insert_whitelist(&db, "10.0.0.5").await;
        insert_whitelist(&db, "10.0.0.7").await;
        set_quota(&db, "10.0.0.5", "day", 1000).await;
        set_quota(&db, "10.0.0.5", "month", 100000).await; // same IP, far limit
        set_quota(&db, "10.0.0.7", "day", 100000).await;

        // Under every limit: nobody banned.
        process_report(
            &db,
            &report(Some("10.0.0.2"), vec![entry("10.0.0.5", 400, 300), entry("10.0.0.7", 10, 0)]),
        )
        .await
        .unwrap();

        let state = make_state(db.clone());
        let resp = handle_list_quotas(axum::Extension(state.clone())).await.unwrap();
        for q in resp.0["quotas"].as_array().unwrap() {
            assert_eq!(q["banned"].as_bool().unwrap(), false, "pre-ban: {}", q);
            assert!(q["banned_at"].is_null(), "pre-ban: {}", q);
        }

        // Cross 10.0.0.5's day limit (1000 bytes): the enforcement bans the IP.
        process_report(&db, &report(Some("10.0.0.2"), vec![entry("10.0.0.5", 200, 100)]))
            .await
            .unwrap();
        let wl = whitelist_row(&db, "10.0.0.5").await.unwrap();
        assert!(wl.banned);
        let banned_at = wl.banned_at.unwrap();

        // The list reports the IP-level fact on every quota row of that IP,
        // with the same ban timestamp and a usage consistent with the fact.
        let resp = handle_list_quotas(axum::Extension(state)).await.unwrap();
        for q in resp.0["quotas"].as_array().unwrap() {
            match q["ip"].as_str().unwrap() {
                "10.0.0.5" => {
                    assert_eq!(q["banned"].as_bool().unwrap(), true, "post-ban: {}", q);
                    let reported =
                        chrono::DateTime::parse_from_rfc3339(q["banned_at"].as_str().unwrap()).unwrap();
                    assert_eq!(reported.timestamp(), banned_at.timestamp(), "banned_at");
                    if q["period_type"].as_str().unwrap() == "day" {
                        // the over-limit quota: the display number and the
                        // ban decision must agree
                        assert!(q["used_bytes"].as_i64().unwrap() >= q["limit_bytes"].as_i64().unwrap(), "{}", q);
                    } else {
                        // same IP, other quota: still banned (IP-level),
                        // this particular quota is not over
                        assert!(q["used_bytes"].as_i64().unwrap() < q["limit_bytes"].as_i64().unwrap(), "{}", q);
                    }
                }
                "10.0.0.7" => {
                    assert_eq!(q["banned"].as_bool().unwrap(), false, "other IP: {}", q);
                    assert!(q["banned_at"].is_null(), "other IP: {}", q);
                }
                other => panic!("unexpected ip {}", other),
            }
        }
    }

    /// Every timestamp the quota list emits is second-precision RFC3339 with
    /// an explicit numeric offset — the exact shape ECMAScript's Date.parse
    /// guarantees (entity default serde uses 6 fraction digits, which JS
    /// only accepts implementation-defined).
    #[tokio::test]
    async fn test_quota_timestamps_js_parseable() {
        let db = Db::memory_db().await;
        register_agent(&db, "10.0.0.2").await;
        insert_whitelist(&db, "10.0.0.5").await;
        set_quota(&db, "10.0.0.5", "hour", 10).await; // tiny limit -> banned on report
        set_quota(&db, "10.0.0.6", "day", 1000).await; // stays unbanned
        process_report(&db, &report(Some("10.0.0.2"), vec![entry("10.0.0.5", 20, 0)]))
            .await
            .unwrap();

        let state = make_state(db.clone());
        let resp = handle_list_quotas(axum::Extension(state)).await.unwrap();
        let body = resp.0;

        let st = body["server_time"].as_str().unwrap();
        assert!(js_rfc3339_secs(st), "server_time: {}", st);
        assert!(chrono::DateTime::parse_from_rfc3339(st).is_ok());

        for q in body["quotas"].as_array().unwrap() {
            for field in ["period_start", "period_end"] {
                let s = q[field].as_str().unwrap();
                assert!(js_rfc3339_secs(s), "{}: {}", field, s);
                assert!(chrono::DateTime::parse_from_rfc3339(s).is_ok());
            }
            if q["banned"].as_bool().unwrap() {
                let s = q["banned_at"].as_str().expect("banned_at must be a string when banned");
                assert!(js_rfc3339_secs(s), "banned_at: {}", s);
                assert!(chrono::DateTime::parse_from_rfc3339(s).is_ok());
            } else {
                assert!(q["banned_at"].is_null(), "banned_at must be null when not banned");
            }
        }
    }

    /// An IP with a quota but not a single hourly usage row reports
    /// used_bytes == 0 (an integer, never null) — the empty-progress-bar
    /// case.
    #[tokio::test]
    async fn test_list_quotas_zero_usage_without_rows() {
        let db = Db::memory_db().await;
        insert_whitelist(&db, "10.0.0.9").await;
        set_quota(&db, "10.0.0.9", "day", 1000).await;

        let state = make_state(db.clone());
        let resp = handle_list_quotas(axum::Extension(state)).await.unwrap();
        let body = resp.0;
        let quotas = body["quotas"].as_array().unwrap();
        assert_eq!(quotas.len(), 1, "unexpected rows: {:?}", quotas);
        let q = &quotas[0];
        assert!(q["used_bytes"].is_i64(), "used_bytes must be an integer, got {}", q["used_bytes"]);
        assert_eq!(q["used_bytes"].as_i64().unwrap(), 0);
        assert_eq!(q["banned"].as_bool().unwrap(), false);
        assert!(q["banned_at"].is_null());
        assert!(q["period_start"].is_string());
        assert!(q["period_end"].is_string());
        // server_time lives at the top level next to quotas
        assert!(body["server_time"].is_string());
        // zero usage rows in the whole database for that IP
        assert_eq!(hour_totals(&db, "10.0.0.9").await, (0, 0, 0));
    }

    /// "2026-12-18T00:00:00+08:00": second-precision RFC3339 with an explicit
    /// numeric offset, checked byte by byte (the dev tree has no regex
    /// dependency; mirrors `valid_hour_key`'s manual style).
    fn js_rfc3339_secs(s: &str) -> bool {
        const SEPARATORS: [(usize, u8); 6] = [(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':'), (22, b':')];
        let b = s.as_bytes();
        if s.len() != 25 || (b[19] != b'+' && b[19] != b'-') {
            return false;
        }
        for (i, c) in SEPARATORS {
            if b[i] != c {
                return false;
            }
        }
        (0..25).all(|i| {
            SEPARATORS.iter().any(|(j, _)| *j == i) || i == 19 || b[i].is_ascii_digit()
        })
    }

    /// End-to-end through the real report handler: HMAC verification, usage
    /// deserialization, agent gating and storage.
    #[tokio::test]
    async fn test_report_peers_end_to_end_usage() {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;

        let db = Db::memory_db().await;
        register_agent(&db, "10.0.0.2").await;
        let state = make_state(db.clone());

        let body = r#"{"reporter":"10.0.0.2/24","peers":[],"usage":[{"ip":"10.0.0.5","up":111,"down":222}]}"#;
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(b"test-secret").unwrap();
        mac.update(body.as_bytes());
        let sig: String = mac
            .finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect();

        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "X-Report-Sig",
            axum::http::HeaderValue::from_str(&sig).unwrap(),
        );

        let resp = crate::restful::admin::peers::handle_report_peers(
            axum::Extension(state.clone()),
            headers,
            body.to_string(),
        )
        .await
        .unwrap();
        assert_eq!(resp.0["ok"], serde_json::json!(true));

        let (bytes, up, down) = hour_totals(&db, "10.0.0.5").await;
        assert_eq!((bytes, up, down), (333, 111, 222));

        // A tampered body fails HMAC and never reaches the DB layer.
        let tampered =
            r#"{"reporter":"10.0.0.2/24","peers":[],"usage":[{"ip":"10.0.0.6","up":999,"down":999}]}"#;
        let result = crate::restful::admin::peers::handle_report_peers(
            axum::Extension(state),
            axum::http::HeaderMap::new(), // no signature at all
            tampered.to_string(),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(usage_row_count(&db).await, 1);
    }

    /// A DB write failure must surface as an error, and the HTTP handler must
    /// turn it into a non-2xx response: the reporter clears its local
    /// increments only after 2xx, so a success answer would silently drop
    /// the delta (the healthy path above must keep answering ok, though).
    #[tokio::test]
    async fn test_db_write_failure_returns_non_2xx() {
        let db = Db::memory_db().await;
        register_agent(&db, "10.0.0.2").await;
        let state = make_state(db.clone());

        // Healthy DB: report is stored and answered with ok.
        let body = r#"{"reporter":"10.0.0.2/24","peers":[],"usage":[{"ip":"10.0.0.5","up":10,"down":5}]}"#;
        let resp = signed_report(state.clone(), body).await.unwrap();
        assert_eq!(resp.0["ok"], serde_json::json!(true));
        assert_eq!(hour_totals(&db, "10.0.0.5").await, (15, 10, 5));

        // Break the storage layer: every further usage write fails.
        db.orm_db()
            .execute_unprepared("DROP TABLE traffic_usage")
            .await
            .unwrap();

        // process_report surfaces the failure...
        let result = process_report(
            &db,
            &report(Some("10.0.0.2"), vec![entry("10.0.0.6", 100, 100)]),
        )
        .await;
        assert!(
            matches!(result, Err(UsageReportError::Upsert { .. })),
            "expected Upsert failure, got {:?}",
            result
        );

        // ...and the real handler turns it into a 500, not an ok.
        let body = r#"{"reporter":"10.0.0.2/24","peers":[],"usage":[{"ip":"10.0.0.6","up":100,"down":100}]}"#;
        match signed_report(state, body).await {
            Err((status, payload)) => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert!(
                    payload.0["error"].as_str().unwrap().contains("usage"),
                    "unexpected error body: {}",
                    payload.0
                );
            }
            Ok(_) => panic!("usage report against a broken DB must fail"),
        }
    }

    /// A quota-enforcement failure also fails the report — and everything the
    /// report already wrote is rolled back, so the reporter's retry re-records
    /// the full delta without double-counting.
    #[tokio::test]
    async fn test_quota_failure_rolls_back_and_errors() {
        let db = Db::memory_db().await;
        register_agent(&db, "10.0.0.2").await;
        db.orm_db()
            .execute_unprepared("DROP TABLE traffic_quota")
            .await
            .unwrap();

        let result = process_report(
            &db,
            &report(Some("10.0.0.2"), vec![entry("10.0.0.5", 100, 50)]),
        )
        .await;
        assert!(
            matches!(result, Err(UsageReportError::Quota { .. })),
            "expected Quota failure, got {:?}",
            result
        );
        // All-or-nothing: the usage row written before the quota failure was
        // rolled back.
        assert_eq!(hour_totals(&db, "10.0.0.5").await, (0, 0, 0));
        assert_eq!(usage_row_count(&db).await, 0);
    }

    /// Entries whose IP belongs to a registered agent are agent<->agent
    /// traffic, not user usage: they must be dropped, and the remaining user
    /// entries of the same report must still be recorded.
    #[tokio::test]
    async fn test_usage_report_drops_agent_ip_entries() {
        let db = Db::memory_db().await;
        register_agent(&db, "10.0.0.2").await;
        // virtual_ip may be stored with the "/24" prefix; the entry side is
        // always a bare IPv4, so the drop check must strip the prefix too.
        register_agent(&db, "10.0.0.3/24").await;

        process_report(
            &db,
            &report(
                Some("10.0.0.2"),
                vec![
                    entry("10.0.0.5", 100, 50), // user device: counted
                    entry("10.0.0.2", 40, 40),  // the reporter agent itself: dropped
                    entry("10.0.0.3", 70, 30),  // the other agent: dropped
                ],
            ),
        )
        .await
        .unwrap();

        assert_eq!(usage_row_count(&db).await, 1);
        let (bytes, up, down) = hour_totals(&db, "10.0.0.5").await;
        assert_eq!((bytes, up, down), (150, 100, 50));
        assert_eq!(hour_totals(&db, "10.0.0.2").await, (0, 0, 0));
        assert_eq!(hour_totals(&db, "10.0.0.3").await, (0, 0, 0));
    }

    /// Concurrent FIRST writes for the same (ip, hour) must not lose
    /// increments: with autocommit statements (no surrounding transaction —
    /// the pre-fix calling shape), the old UPDATE-then-INSERT sequence let
    /// two racing first writers both see "no row", one INSERT win and the
    /// other lose its whole delta to the unique index
    /// (ip, period_type, period_key). The atomic INSERT ... ON CONFLICT DO
    /// UPDATE keeps every delta. Uses a file-backed DB so the pool really
    /// opens several connections — each ":memory:" pool connection is a
    /// separate database, which would make the race unrepresentable.
    #[tokio::test]
    async fn test_concurrent_first_write_no_increment_lost() {
        let path = std::env::temp_dir()
            .join(format!("et-web-traffic-race-{}.db", std::process::id()))
            .to_str()
            .unwrap()
            .to_string();
        // Remove a stale file from a crashed earlier run.
        remove_db_files(&path);
        let db = Db::new(&path).await.unwrap();

        // Many rounds: every round races 8 first writes for a fresh IP.
        for round in 0..20u32 {
            let ip = format!("10.1.{}.{}", round / 250 + 1, round % 250 + 1);
            let mut handles = Vec::new();
            for _ in 0..8 {
                let db = db.clone();
                let ip = ip.clone();
                handles.push(tokio::spawn(async move {
                    upsert_hour_row(db.orm_db(), &ip, "2026-12-15T20", 100, 100).await
                }));
            }
            for h in handles {
                h.await.unwrap().unwrap();
            }
            let (bytes, up, down) = hour_totals(&db, &ip).await;
            assert_eq!(
                (bytes, up, down),
                (1600, 800, 800),
                "round {} (ip {}): increments lost",
                round,
                ip
            );
            assert_eq!(bytes, up + down, "bytes must stay upload + download");
        }

        drop(db);
        remove_db_files(&path);
    }

    /// End-to-end variant: concurrent full reports (one per registered agent)
    /// for the same fresh user IP must all land — the transactional pipeline
    /// must neither deadlock nor drop a delta under contention.
    #[tokio::test]
    async fn test_concurrent_first_report_no_increment_lost() {
        let path = std::env::temp_dir()
            .join(format!("et-web-traffic-report-race-{}.db", std::process::id()))
            .to_str()
            .unwrap()
            .to_string();
        // Remove a stale file from a crashed earlier run.
        remove_db_files(&path);
        let db = Db::new(&path).await.unwrap();

        // One registered agent per concurrent reporter.
        let reporters: Vec<String> = (2..10).map(|i| format!("10.0.1.{}", i)).collect();
        for r in &reporters {
            register_agent(&db, r).await;
        }

        let mut handles = Vec::new();
        for r in reporters {
            let db = db.clone();
            let req = report(Some(&r), vec![entry("10.0.0.5", 100, 100)]);
            handles.push(tokio::spawn(async move { process_report(&db, &req).await }));
        }
        for h in handles {
            h.await.unwrap().unwrap();
        }

        // Exactly one hour row holding every increment, invariant intact.
        assert_eq!(usage_row_count(&db).await, 1);
        let (bytes, up, down) = hour_totals(&db, "10.0.0.5").await;
        assert_eq!((bytes, up, down), (1600, 800, 800));
        assert_eq!(bytes, up + down, "bytes must stay upload + download");

        drop(db);
        remove_db_files(&path);
    }

    /// End-to-end: a usage entry that omits `down` (older agent build) must
    /// default it to 0 and still be stored, not fail the request.
    #[tokio::test]
    async fn test_report_with_missing_updown_fields() {
        let db = Db::memory_db().await;
        register_agent(&db, "10.0.0.2").await;
        let state = make_state(db.clone());

        let body = r#"{"reporter":"10.0.0.2/24","peers":[],"usage":[{"ip":"10.0.0.5","up":111},{"ip":"10.0.0.6"}]}"#;
        let resp = signed_report(state, body).await.unwrap();
        assert_eq!(resp.0["ok"], serde_json::json!(true));

        assert_eq!(hour_totals(&db, "10.0.0.5").await, (111, 111, 0));
        // The (0, 0) entry is not worth a row at all.
        assert_eq!(hour_totals(&db, "10.0.0.6").await, (0, 0, 0));
        assert_eq!(usage_row_count(&db).await, 1);
    }
}
