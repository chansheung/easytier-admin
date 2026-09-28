use axum::{Extension, Json, extract::Query, http::StatusCode};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use crate::db::entity::{admin_audit_log, ip_whitelist, traffic_quota, traffic_usage};
use sea_orm::{EntityTrait, ColumnTrait, QueryFilter, QueryOrder, ActiveModelTrait};
use sea_orm::sea_query::Expr;
use sea_orm::ActiveValue::Set;
use chrono::Local;

use super::AdminState;
use super::peers::ReportPeersRequest;

pub struct TrafficState {
    snapshots: Mutex<HashMap<(String, String), (u64, u64)>>,
    started_at: Instant,
}

impl TrafficState {
    pub fn new() -> Self {
        Self {
            snapshots: Mutex::new(HashMap::new()),
            started_at: Instant::now(),
        }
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
    use chrono::Datelike as _;
    let now = Local::now();
    let now_key = now.format("%Y-%m-%dT%H").to_string();
    let start_key = match period_type {
        "hour" => now_key.clone(),
        "week" => {
            let d = now.date_naive();
            let monday = d - chrono::Duration::days(d.weekday().num_days_from_monday() as i64);
            monday.format("%Y-%m-%dT00").to_string()
        }
        "month" => now.format("%Y-%m-01T00").to_string(),
        _ => now.format("%Y-%m-%dT00").to_string(), // day and unknown
    };
    (start_key, now_key)
}

/// Sum the hourly rows inside the current period window for one IP, i.e.
/// that IP's usage so far in this hour/day/week/month.
async fn sum_hourly_window(
    conn: &sea_orm::DatabaseConnection,
    ip: &str,
    period_type: &str,
) -> i64 {
    let (start, end) = period_window(period_type);
    traffic_usage::Entity::find()
        .filter(traffic_usage::Column::Ip.eq(ip))
        .filter(traffic_usage::Column::PeriodType.eq("hour"))
        .filter(traffic_usage::Column::PeriodKey.gte(start))
        .filter(traffic_usage::Column::PeriodKey.lte(end))
        .all(conn)
        .await
        .map(|rows| rows.iter().map(|r| r.bytes).sum())
        .unwrap_or(0)
}

/// Accumulate `delta` into the IP's current-hour row. Atomic UPSERT: bump
/// the existing row, insert when no row matched.
async fn upsert_hour_row(
    conn: &sea_orm::DatabaseConnection,
    ip: &str,
    hour_key: &str,
    delta: u64,
) {
    use sea_orm::sea_query::Expr;
    let delta_i = delta as i64;
    let result = traffic_usage::Entity::update_many()
        .col_expr(traffic_usage::Column::Bytes, Expr::col(traffic_usage::Column::Bytes).add(delta_i))
        .filter(traffic_usage::Column::Ip.eq(ip))
        .filter(traffic_usage::Column::PeriodType.eq("hour"))
        .filter(traffic_usage::Column::PeriodKey.eq(hour_key))
        .exec(conn).await;
    if result.map(|r| r.rows_affected).unwrap_or(0) == 0 {
        let new_row = traffic_usage::ActiveModel {
            ip: Set(ip.to_string()),
            period_type: Set("hour".to_string()),
            period_key: Set(hour_key.to_string()),
            bytes: Set(delta_i),
            updated_at: Set(Local::now().fixed_offset()),
            ..Default::default()
        };
        if let Err(e) = new_row.insert(conn).await {
            tracing::error!("Failed to insert traffic_usage for {}: {}", ip, e);
        }
    }
}

async fn record_audit(
    db: &sea_orm::DatabaseConnection,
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
    if let Err(e) = row.insert(db).await {
        tracing::error!("Failed to write audit log ({} {}): {}", event, ip, e);
    }
}

pub async fn process_report(state: &AdminState, req: &ReportPeersRequest) {
    let reporter = match &req.reporter {
        Some(r) if !r.is_empty() => r.as_str(),
        _ => return,
    };

    let traffic_state = match &state.traffic_state {
        Some(ts) => ts,
        None => return,
    };

    let in_cooldown = traffic_state.started_at.elapsed() < std::time::Duration::from_secs(90);

    // Compute deltas while holding the snapshot lock, then release it before
    // doing any async DB work so the future stays `Send`.
    let deltas: Vec<(String, u64)> = {
        let mut snapshots = traffic_state.snapshots.lock().unwrap();
        let mut out = Vec::new();
        for peer in &req.peers {
            let Some(ip) = &peer.ip else { continue };
            let rx = peer.rx_bytes.unwrap_or(0);
            let tx = peer.tx_bytes.unwrap_or(0);
            if rx == 0 && tx == 0 { continue; }

            let key = (reporter.to_string(), ip.clone());
            let (delta_rx, delta_tx) = match snapshots.get(&key) {
                Some(&(prx, ptx)) => (rx.saturating_sub(prx), tx.saturating_sub(ptx)),
                None => (0u64, 0u64),
            };
            snapshots.insert(key, (rx, tx));

            if in_cooldown { continue; }
            let delta = delta_rx + delta_tx;
            if delta == 0 { continue; }
            out.push((ip.clone(), delta));
        }

        // Clean up stale entries for this reporter that are no longer being reported.
        // Without this, the snapshots map grows unbounded as peers come and go.
        let current_ips: std::collections::HashSet<&str> = req.peers.iter()
            .filter_map(|p| p.ip.as_deref())
            .collect();
        snapshots.retain(|(r, ip), _| r.as_str() != reporter || current_ips.contains(ip.as_str()));

        out
    }; // MutexGuard dropped here

    let db_conn = state.db.orm_db();
    for (ip, delta) in deltas {
        // Record the hourly series first: it is the single source of truth
        // for both the usage view (arbitrary time windows) and quota checks
        // (each period sums a window of hourly rows).
        let hour_key = current_period_key("hour");
        upsert_hour_row(db_conn, &ip, &hour_key, delta).await;

        let quotas = traffic_quota::Entity::find()
            .filter(traffic_quota::Column::Ip.eq(&ip))
            .filter(traffic_quota::Column::Enabled.eq(true))
            .all(db_conn).await;

        if let Ok(quotas) = quotas {
            for quota in quotas {
                let current = sum_hourly_window(db_conn, &ip, &quota.period_type).await;

                if current >= quota.limit_bytes {
                    // Mark the whitelist rows banned instead of deleting them:
                    // the IP reservation and hostname binding survive, and the
                    // row is simply excluded from the exported whitelist until
                    // the period rolls over (auto) or an admin unbans it.
                    let now = Local::now().fixed_offset();
                    let result = ip_whitelist::Entity::update_many()
                        .col_expr(ip_whitelist::Column::Banned, Expr::value(true))
                        .col_expr(ip_whitelist::Column::BannedAt, Expr::value(Some(now)))
                        .filter(ip_whitelist::Column::Ip.eq(&ip))
                        .filter(ip_whitelist::Column::Banned.eq(false))
                        .exec(db_conn).await;
                    match result {
                        Ok(r) if r.rows_affected > 0 => {
                            tracing::warn!("Blocked IP {} (quota exceeded: {} >= {}, period={})", ip, current, quota.limit_bytes, quota.period_type);
                            record_audit(
                                db_conn,
                                "quota_ban",
                                &ip,
                                None,
                                format!("用量 {} 字节 ≥ 限额 {} 字节（{}），已封禁", current, quota.limit_bytes, quota.period_type),
                            ).await;
                        }
                        Ok(_) => {} // already banned, no transition to record
                        Err(e) => tracing::error!("FAILED to ban IP {} after quota exceeded: {}", ip, e),
                    }
                }
            }
        }
    }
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
            let used = sum_hourly_window(conn, &ip, &q.period_type).await;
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

pub async fn handle_manual_unban(
    Extension(state): Extension<AdminState>,
    Json(req): Json<UnbanRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if req.ip.parse::<std::net::IpAddr>().is_err() {
        return Err((StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "invalid ip"}))));
    }
    let db_conn = state.db.orm_db();

    let now_unset: Option<chrono::DateTime<chrono::FixedOffset>> = None;
    let result = ip_whitelist::Entity::update_many()
        .col_expr(ip_whitelist::Column::Banned, sea_orm::sea_query::Expr::value(false))
        .col_expr(ip_whitelist::Column::BannedAt, sea_orm::sea_query::Expr::value(now_unset))
        .filter(ip_whitelist::Column::Ip.eq(&req.ip))
        .filter(ip_whitelist::Column::Banned.eq(true))
        .exec(db_conn).await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": e.to_string()}))))?;
    if result.rows_affected == 0 {
        return Err((StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "该 IP 未处于封禁状态"}))));
    }

    // Reset the usage counters: with usage still at/above the limit the next
    // report delta would re-ban within seconds, so "手动解禁即可继续使用"
    // requires restarting the count for this IP.
    traffic_usage::Entity::delete_many()
        .filter(traffic_usage::Column::Ip.eq(&req.ip))
        .exec(db_conn).await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": e.to_string()}))))?;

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
    Ok(Json(serde_json::json!({"quotas": quotas})))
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
    total: i64,
    last_key: String,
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
            "SELECT ip, SUM(bytes) AS total, MAX(period_key) AS last_key \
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
    // device each IP is. Duplicate whitelist rows per IP may exist; prefer a
    // non-empty comment, then hostname.
    let mut labels: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
    if !rows.is_empty() {
        let ips: Vec<String> = rows.iter().map(|r| r.ip.clone()).collect();
        let wl_rows = ip_whitelist::Entity::find()
            .filter(ip_whitelist::Column::Ip.is_in(ips))
            .all(db_conn).await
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
    }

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

    #[test]
    fn test_delta_calculation() {
        // 模拟增量计算逻辑：max(0, cur - prev) 宁漏不溢
        let prev_rx: u64 = 1000;
        let prev_tx: u64 = 500;

        // 正常增量
        let cur_rx: u64 = 1500;
        let cur_tx: u64 = 800;
        let delta_rx = cur_rx.saturating_sub(prev_rx);
        let delta_tx = cur_tx.saturating_sub(prev_tx);
        assert_eq!(delta_rx, 500);
        assert_eq!(delta_tx, 300);
        assert_eq!(delta_rx + delta_tx, 800);

        // conn 重建导致计数器回退：cur < prev → Δ=0（宁漏不溢）
        let new_rx: u64 = 200; // conn 重建后从更小的值开始
        let new_tx: u64 = 100;
        let d_rx = new_rx.saturating_sub(prev_rx); // 200 - 1000 = 0 (saturating)
        let d_tx = new_tx.saturating_sub(prev_tx); // 100 - 500 = 0
        assert_eq!(d_rx, 0);
        assert_eq!(d_tx, 0);
    }

    #[test]
    fn test_traffic_state_cooldown() {
        let state = TrafficState::new();
        // 刚创建应该处于冷却期（90s内）
        assert!(state.started_at.elapsed() < std::time::Duration::from_secs(90));
    }
}
