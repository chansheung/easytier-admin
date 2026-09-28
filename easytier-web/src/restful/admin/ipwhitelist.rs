use axum::{
    Extension,
    http::StatusCode,
    Json,
};
use sea_orm::{
    EntityTrait, Set,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::{AdminState, ApiOk};
use crate::db::entity;

#[derive(Debug, Deserialize)]
pub struct CreateWhitelistRequest {
    pub ip: String,
    pub comment: Option<String>,
    pub hostname: Option<String>,
}
#[derive(Debug, Serialize)]
pub struct WhitelistEntry {
    pub id: i32,
    pub ip: String,
    pub comment: Option<String>,
    pub hostname: Option<String>,
    pub created_by: String,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub banned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub banned_at: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct WhitelistResponse {
    pub entries: Vec<WhitelistEntry>,
}

#[derive(Debug, Deserialize)]
pub struct DeleteWhitelistRequest {
    pub id: i32,
}

#[derive(Debug, Deserialize)]
pub struct ClientConfigQuery {
    pub ip: String,
}

#[derive(Debug, Serialize)]
pub struct ClientConfigResponse {
    pub config: String,
}

fn toml_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Generate a ready-to-import client TOML for a whitelisted IP.
/// Network identity comes from the admin core's own config file; the peer
/// uri comes from CLIENT_PEER_URI env (deployment-specific: public address
/// in production), falling back to the browser's host + the core's tcp
/// listener port.
pub async fn handle_client_config(
    Extension(state): Extension<AdminState>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(req): axum::extract::Query<ClientConfigQuery>,
) -> Result<Json<ClientConfigResponse>, (StatusCode, Json<serde_json::Value>)> {
    use sea_orm::ColumnTrait as _;
    use sea_orm::QueryFilter as _;

    let ip: std::net::IpAddr = req.ip.trim().parse().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "invalid ip"})),
        )
    })?;

    let row = entity::ip_whitelist::Entity::find()
        .filter(entity::ip_whitelist::Column::Ip.eq(ip.to_string()))
        .one(state.db.orm_db())
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
            )
        })?
        .ok_or((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "ip not in whitelist"})),
        ))?;

    if row.banned {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "该 IP 因流量超限处于封禁状态，解禁后才能生成配置"})),
        ));
    }

    let core_path =
        std::env::var("CORE_CONFIG").unwrap_or_else(|_| "/etc/easytier/core.toml".to_string());
    let content = std::fs::read_to_string(&core_path).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("read core config {} failed: {}", core_path, e)})),
        )
    })?;
    let cfg: toml::Value = content.parse().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("parse core config failed: {}", e)})),
        )
    })?;

    let net_err = || {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "core config missing network_identity"})),
        )
    };
    let network_name = cfg
        .get("network_identity")
        .and_then(|v| v.get("network_name"))
        .and_then(|v| v.as_str())
        .ok_or_else(net_err)?
        .to_string();

    // guest entries (linked to their issuing secret) must NEVER get the main
    // network secret: it is a permanent full-membership credential that
    // bypasses guest expiry/revocation and the guest reachability limits.
    let network_secret = if let Some(sid) = row.network_secret_id {
        let s = entity::network_secrets::Entity::find_by_id(sid as i32)
            .one(state.db.orm_db())
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
                )
            })?
            .ok_or((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "该访客密钥已被吊销，无法生成配置；请重新签发"})),
            ))?;
        if !s.is_active {
            return Err((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "该访客密钥已被吊销，无法生成配置；请重新签发"})),
            ));
        }
        if s.expires_at.map_or(false, |exp| exp <= chrono::Utc::now().fixed_offset()) {
            return Err((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "该访客密钥已过期，无法生成配置；请重新签发"})),
            ));
        }
        s.secret
    } else {
        cfg.get("network_identity")
            .and_then(|v| v.get("network_secret"))
            .and_then(|v| v.as_str())
            .ok_or_else(net_err)?
            .to_string()
    };

    // peer uris mirror the core's own listeners (one [[peer]] per scheme,
    // official client style: tcp + udp). The host comes from CLIENT_PEER_URI
    // env (deployment-specific: public address in production), falling back
    // to the browser's host. CLIENT_PEER_URI's port overrides each scheme's
    // own listener port (NAT port mapping).
    let listener_pairs: Vec<(String, String)> = cfg
        .get("listeners")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|l| l.as_str())
                .filter_map(|l| {
                    let (scheme, rest) = l.trim().split_once("://")?;
                    let port = rest.rsplit(':').next()?.to_string();
                    Some((scheme.to_string(), port))
                })
                .filter(|(_, p)| !p.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let (host, port_override, override_uri) = match std::env::var("CLIENT_PEER_URI") {
        Ok(u) if !u.trim().is_empty() => {
            let u = u.trim().to_string();
            let rest = u.split_once("://").map(|(_, r)| r).unwrap_or(u.as_str());
            let host = rest.rsplit_once(':').map(|(h, _)| h).unwrap_or(rest).to_string();
            let port = rest.rsplit_once(':').map(|(_, p)| p).filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())).map(|p| p.to_string());
            let known_scheme = u.split_once("://").map(|(s, _)| s).map(|s| listener_pairs.iter().any(|(ls, _)| ls == s)).unwrap_or(false);
            if host.is_empty() {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": "CLIENT_PEER_URI has no host"})),
                ));
            }
            (host, port, if known_scheme { None } else { Some(u) })
        }
        _ => {
            let host = headers
                .get(axum::http::header::HOST)
                .and_then(|h| h.to_str().ok())
                .unwrap_or("")
                .split(':')
                .next()
                .unwrap_or("")
                .to_string();
            if host.is_empty() {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": "cannot determine server address; set CLIENT_PEER_URI on the admin container"})),
                ));
            }
            (host, None, None)
        }
    };

    let mut uris: Vec<String> = Vec::new();
    if let Some(u) = override_uri {
        uris.push(u);
    }
    if listener_pairs.is_empty() {
        uris.push(format!("tcp://{}:{}", host, port_override.as_deref().unwrap_or("22010")));
    } else {
        for (scheme, port) in &listener_pairs {
            let u = format!("{}://{}:{}", scheme, host, port_override.as_deref().unwrap_or(port));
            if !uris.contains(&u) {
                uris.push(u);
            }
        }
    }

    // subnet prefix mirrors the core's own ipv4 setting
    let prefix = cfg
        .get("ipv4")
        .and_then(|v| v.as_str())
        .and_then(|s| s.split('/').nth(1))
        .unwrap_or("24")
        .to_string();

    let mut out = String::new();
    out.push_str(&format!("ipv4 = \"{}/{}\"\n", ip, prefix));
    // pin the hostname too when one is bound, so hostname whitelist
    // enforcement accepts this client as-is
    if let Some(h) = row.hostname.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!("hostname = \"{}\"\n", toml_escape(h)));
    }
    out.push_str("\n[network_identity]\n");
    out.push_str(&format!("network_name = \"{}\"\n", toml_escape(&network_name)));
    out.push_str(&format!("network_secret = \"{}\"\n", toml_escape(&network_secret)));
    for uri in &uris {
        out.push_str("\n[[peer]]\n");
        out.push_str(&format!("uri = \"{}\"\n", toml_escape(uri)));
    }

    tracing::info!("Admin {} generated client config for ip {}", state.admin_username, ip);
    Ok(Json(ClientConfigResponse { config: out }))
}

pub async fn handle_list_whitelist(
    Extension(state): Extension<AdminState>,
) -> Result<Json<WhitelistResponse>, (StatusCode, Json<serde_json::Value>)> {
    let entries = entity::ip_whitelist::Entity::find()
        .all(state.db.orm_db())
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
            )
        })?;

    let last_seen_rows = entity::peer_last_seen::Entity::find()
        .all(state.db.orm_db())
        .await
        .unwrap_or_default();
    let last_seen_map: std::collections::HashMap<String, chrono::DateTime<chrono::FixedOffset>> =
        last_seen_rows.into_iter().map(|r| (r.ip, r.last_seen)).collect();

    // peer 上报周期 30s；一个周期内仍在报表中即视为在线，多容忍一个周期抖动
    let now = chrono::Utc::now();
    let online_cutoff = chrono::Duration::seconds(90);

    let list: Vec<WhitelistEntry> = entries
        .into_iter()
        .map(|e| {
            let seen = last_seen_map.get(&e.ip).copied();
            let online = seen.map_or(false, |t| now.signed_duration_since(t) < online_cutoff);
            WhitelistEntry {
                id: e.id,
                ip: e.ip,
                comment: e.comment,
                hostname: if e.hostname.as_ref().map_or(true, |s| s.is_empty()) { None } else { e.hostname },
                created_by: e.created_by,
                created_at: e.created_at.to_rfc3339(),
                last_seen: seen.map(|t| t.to_rfc3339()),
                online,
                banned: e.banned,
                banned_at: e.banned_at.map(|t| t.to_rfc3339()),
            }
        })
        .collect();

    Ok(Json(WhitelistResponse { entries: list }))
}

pub async fn handle_create_whitelist(
    Extension(state): Extension<AdminState>,
    Json(req): Json<CreateWhitelistRequest>,
) -> Result<Json<ApiOk>, (StatusCode, Json<serde_json::Value>)> {
    let entry = entity::ip_whitelist::ActiveModel {
        ip: Set(req.ip),
        comment: Set(req.comment),
        hostname: Set(req.hostname),
        created_by: Set(state.admin_username.clone()),
        created_at: Set(Utc::now().fixed_offset()),
        ..Default::default()
    };

    entity::ip_whitelist::Entity::insert(entry)
        .exec(state.db.orm_db())
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
            )
        })?;

    Ok(Json(ApiOk { ok: true }))
}

pub async fn handle_delete_whitelist(
    Extension(state): Extension<AdminState>,
    Json(req): Json<DeleteWhitelistRequest>,
) -> Result<Json<ApiOk>, (StatusCode, Json<serde_json::Value>)> {
    // fetch first so a linked guest secret can be deleted along with the row
    let row = entity::ip_whitelist::Entity::find_by_id(req.id)
        .one(state.db.orm_db())
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
            )
        })?
        .ok_or((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "Entry not found"})),
        ))?;

    entity::ip_whitelist::Entity::delete_by_id(req.id)
        .exec(state.db.orm_db())
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
            )
        })?;

    // guest rows carry their issuing secret; leaving it behind keeps a valid
    // credential in the sync file with no remaining purpose
    if let Some(sid) = row.network_secret_id {
        entity::network_secrets::Entity::delete_by_id(sid as i32)
            .exec(state.db.orm_db())
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
                )
            })?;
        tracing::info!(
            "Admin {} deleted ip whitelist id={} with linked network secret id={}",
            state.admin_username,
            req.id,
            sid
        );
    } else {
        tracing::info!("Admin {} deleted ip whitelist id={}", state.admin_username, req.id);
    }
    Ok(Json(ApiOk { ok: true }))
}
#[derive(Debug, Deserialize)]
pub struct UnbindWhitelistRequest {
    pub id: i32,
}

pub async fn handle_unbind_whitelist(
    Extension(state): Extension<AdminState>,
    Json(req): Json<UnbindWhitelistRequest>,
) -> Result<Json<ApiOk>, (StatusCode, Json<serde_json::Value>)> {
    use sea_orm::ActiveModelTrait as _;

    let entry: entity::ip_whitelist::ActiveModel = entity::ip_whitelist::Entity::find_by_id(req.id)
        .one(state.db.orm_db())
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": format!("DB error: {:?}", e)}))))?
        .ok_or((StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "Entry not found"}))))?
        .into();

    let mut entry: entity::ip_whitelist::ActiveModel = entry;
    entry.hostname = Set(None);
    entry.update(state.db.orm_db()).await.map_err(|e| {
        (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": format!("DB error: {:?}", e)})))
    })?;

    tracing::info!("Admin {} unbound hostname for ip whitelist id={}", state.admin_username, req.id);
    Ok(Json(ApiOk { ok: true }))
}
/// Input-prefix of the virtual subnet for pre-filling IP forms, e.g. "10.99.1.".
/// Derived from the core's `ipv4` CIDR (CORE_CONFIG, default /etc/easytier/core.toml);
/// falls back to the most common first-three-octet group among whitelist rows.
/// Number of pre-filled octets = whole octets covered by the prefix length
/// (a /24 fills three, a /16 fills two), clamped to 1..=3.
fn cidr_input_prefix(cidr: &str) -> Option<String> {
    use std::net::Ipv4Addr;

    let (ip_str, len_str) = match cidr.split_once('/') {
        Some((ip, len)) => (ip, len),
        None => (cidr, "24"),
    };
    let ip: Ipv4Addr = ip_str.trim().parse().ok()?;
    let prefix_len: u32 = len_str.trim().parse().unwrap_or(24).min(32);
    let mask: u32 = if prefix_len == 0 {
        0
    } else {
        u32::MAX << (32 - prefix_len)
    };
    let network = u32::from(ip) & mask;
    let octets = network.to_be_bytes();
    let n = (prefix_len / 8).clamp(1, 3) as usize;
    Some(
        octets[..n]
            .iter()
            .map(|o| o.to_string())
            .collect::<Vec<_>>()
            .join(".")
            + ".",
    )
}


pub async fn handle_network_info(
    Extension(state): Extension<AdminState>,
) -> Json<serde_json::Value> {
    use sea_orm::{EntityTrait, QuerySelect as _};

    // Prefer the core config: it is the source of truth for the virtual subnet.
    let cfg_path = std::env::var("CORE_CONFIG")
        .unwrap_or_else(|_| "/etc/easytier/core.toml".to_string());
    if let Ok(content) = std::fs::read_to_string(&cfg_path) {
        for line in content.lines() {
            let l = line.trim();
            if let Some(rest) = l.strip_prefix("ipv4") {
                if let Some(v) = rest.trim_start().strip_prefix('=') {
                    if let Some(prefix) = cidr_input_prefix(v.trim().trim_matches('"')) {
                        return Json(serde_json::json!({ "ip_prefix": prefix }));
                    }
                }
            }
        }
    }

    // Fallback: infer from existing whitelist rows (majority /24 group).
    let ips: Vec<String> = entity::ip_whitelist::Entity::find()
        .select_only()
        .column(entity::ip_whitelist::Column::Ip)
        .into_tuple()
        .all(state.db.orm_db())
        .await
        .unwrap_or_default();
    let mut counts: std::collections::HashMap<String, usize> = Default::default();
    for ip in ips.iter() {
        let octets: Vec<&str> = ip.split('.').collect();
        if octets.len() == 4 && octets.iter().all(|o| o.parse::<u8>().is_ok()) {
            *counts.entry(format!("{}.", octets[..3].join("."))).or_default() += 1;
        }
    }
    let prefix = counts
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|(k, _)| k)
        .unwrap_or_default();
    Json(serde_json::json!({ "ip_prefix": prefix }))
}

#[cfg(test)]
mod tests {
    use super::cidr_input_prefix;

    #[test]
    fn test_cidr_input_prefix() {
        assert_eq!(cidr_input_prefix("10.99.1.1/24").as_deref(), Some("10.99.1."));
        assert_eq!(cidr_input_prefix("10.0.210.1/24").as_deref(), Some("10.0.210."));
        assert_eq!(cidr_input_prefix("172.16.5.9/16").as_deref(), Some("172.16."));
        assert_eq!(cidr_input_prefix("10.1.2.3").as_deref(), Some("10.1.2."));
        assert_eq!(cidr_input_prefix("garbage"), None);
    }
}
