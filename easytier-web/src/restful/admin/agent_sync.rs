// Agent-side secrets sync endpoint. Agents (which run the fork core and need
// to accept guest peers) pull the current guest secret set from here.
//
// Unlike /api/v1/public/whitelist.json, guest secrets grant network access,
// so this endpoint must never respond in plaintext:
//   - request auth: X-Report-Sig = HMAC-SHA256(shared secret, body), the same
//     scheme as the traffic reporter
//   - response body: AES-256-GCM sealed with a key derived from the shared
//     secret, so plain HTTP transit does not leak secrets
use axum::{
    http::{HeaderMap, StatusCode},
    Extension, Json,
};
use hmac::{Hmac, Mac};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use sha2::{Digest, Sha256};
use serde::{Deserialize, Serialize};

use super::AdminState;
use crate::db::entity;

type HmacSha256 = Hmac<Sha256>;

const SYNC_KEY_INFO: &[u8] = b"agent-secrets-sync";

/// Request body (HMAC-covered) the agent's sync daemon posts. `agent_ip` is
/// the agent's own virtual IPv4, used to pick the secrets in scope for it.
/// Older daemons post `{}`; that yields network-wide secrets only.
#[derive(Debug, Default, Deserialize)]
pub struct AgentSecretsRequest {
    #[serde(default)]
    pub agent_ip: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AgentSecretsResponse {
    /// hex-encoded 12-byte AES-GCM nonce
    pub nonce: String,
    /// hex-encoded ciphertext || 16-byte tag
    pub ciphertext: String,
}

pub fn derive_sync_key(secret: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(secret.as_bytes());
    h.update(SYNC_KEY_INFO);
    h.finalize().into()
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

pub async fn handle_agent_secrets(
    Extension(state): Extension<AdminState>,
    headers: HeaderMap,
    body: String,
) -> Result<Json<AgentSecretsResponse>, (StatusCode, Json<serde_json::Value>)> {
    let secret = match &state.traffic_report_secret {
        Some(s) if !s.is_empty() => s.clone(),
        _ => {
            tracing::warn!("Agent secrets sync rejected: shared secret not configured");
            return Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({"error": "secrets sync not configured"})),
            ));
        }
    };

    // HMAC auth over the (possibly empty) request body
    let sig = headers.get("X-Report-Sig").and_then(|v| v.to_str().ok());
    let sig_bytes: Vec<u8> = match sig.map(|s| {
        (0..s.len())
            .step_by(2)
            .filter_map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
            .collect::<Vec<u8>>()
    }) {
        Some(b) if b.len() == 32 => b,
        _ => {
            return Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({"error": "Missing or invalid signature"})),
            ))
        }
    };
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": format!("HMAC init failed: {:?}", e)}))))?;
    mac.update(body.as_bytes());
    if mac.verify_slice(&sig_bytes).is_err() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "Invalid signature"})),
        ));
    }

    // The agent identifies itself inside the HMAC-covered body, so the claim
    // cannot be altered in transit. Only secrets whose scope includes this
    // agent are returned. A body without an agent_ip (pre-scope daemon, or a
    // daemon that could not read its own IP) only receives network-wide
    // secrets: scoping must fail closed, never silently hand out every key.
    let agent_ip = serde_json::from_str::<AgentSecretsRequest>(body.as_str())
        .ok()
        .and_then(|r| r.agent_ip)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if agent_ip.is_none() {
        tracing::info!(
            "Agent secrets sync request carries no agent_ip; returning network-wide secrets only"
        );
    }

    // active + unexpired secrets only. Expiry is filtered in Rust: the
    // SQLite column stores mixed-offset datetime strings, so an SQL string
    // comparison across +00:00 / +08:00 rows is not reliable.
    let now = chrono::Utc::now();
    let rows = entity::network_secrets::Entity::find()
        .filter(entity::network_secrets::Column::IsActive.eq(true))
        .all(state.db.orm_db())
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
            )
        })?;
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|r| match r.expires_at {
            Some(t) => chrono::DateTime::parse_from_rfc3339(&t.to_rfc3339())
                .map(|t| t.with_timezone(&chrono::Utc) > now)
                .unwrap_or(false),
            None => true,
        })
        .filter(|r| match &agent_ip {
            Some(ip) => super::guest_secrets::secret_applies_to_agent(&r.allowed_agents, ip),
            None => r.allowed_agents.is_none(),
        })
        .collect();

    // same shape as the admin's local /tmp/network_secrets.json export
    let payload: Vec<serde_json::Value> = rows
        .iter()
        .map(|s| serde_json::json!({ "secret": s.secret }))
        .collect();
    let plaintext = serde_json::to_vec(&payload).unwrap_or_default();

    // seal with AES-256-GCM
    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
    use ring::rand::{SecureRandom, SystemRandom};
    let key = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, &derive_sync_key(&secret)).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("AES key init failed: {:?}", e)})),
            )
        })?,
    );
    let mut nonce_bytes = [0u8; 12];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("rng failed: {:?}", e)})),
            )
        })?;
    let mut in_out = plaintext;
    let tag = key
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::empty(),
            &mut in_out,
        )
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("seal failed: {:?}", e)})),
            )
        })?;
    in_out.extend_from_slice(tag.as_ref());

    Ok(Json(AgentSecretsResponse {
        nonce: to_hex(&nonce_bytes),
        ciphertext: to_hex(&in_out),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::restful::admin::guest_secrets::{self, CreateSecretRequest};
    use axum::Extension;
    use std::sync::Arc;

    fn make_state(db: Db) -> AdminState {
        AdminState {
            client_mgr: Arc::new(crate::client_manager::ClientManager::new(db.clone(), None)),
            db,
            admin_username: "admin".to_string(),
            admin_password_hash: password_auth::generate_hash("test-password"),
            jwt_secret: Arc::new("test-jwt-secret".to_string()),
            peer_store: None,
            traffic_state: Some(Arc::new(crate::restful::admin::traffic::TrafficState)),
            traffic_report_secret: Some("test-secret".to_string()),
        }
    }

    async fn issue(state: AdminState, name: &str, scope: Option<Vec<String>>) -> String {
        guest_secrets::handle_create_secret(
            Extension(state),
            axum::Json(CreateSecretRequest {
                name: name.to_string(),
                secret: None,
                virtual_ip: None,
                max_use_hours: 24,
                allowed_agents: scope,
            }),
        )
        .await
        .unwrap()
        .0
        .secret
    }

    /// POST with a valid HMAC over `body`, then decrypt the sealed response
    /// back into the plain secret list the daemon would write to disk.
    async fn secrets_for(state: AdminState, body: &str) -> Result<Vec<String>, StatusCode> {
        let mut mac = HmacSha256::new_from_slice(b"test-secret").unwrap();
        mac.update(body.as_bytes());
        let sig: String = mac.finalize().into_bytes().iter().map(|b| format!("{:02x}", b)).collect();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("X-Report-Sig", axum::http::HeaderValue::from_str(&sig).unwrap());

        let Json(resp) = handle_agent_secrets(Extension(state), headers, body.to_string())
            .await
            .map_err(|(s, _)| s)?;

        let nonce_hex = (0..resp.nonce.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&resp.nonce[i..i + 2], 16).unwrap())
            .collect::<Vec<u8>>();
        let mut ct: Vec<u8> = (0..resp.ciphertext.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&resp.ciphertext[i..i + 2], 16).unwrap())
            .collect();
        use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
        let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &derive_sync_key("test-secret")).unwrap());
        let mut nonce = [0u8; 12];
        nonce.copy_from_slice(&nonce_hex);
        let plain = key
            .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut ct)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let list: Vec<serde_json::Value> = serde_json::from_slice(plain).unwrap();
        Ok(list.into_iter().map(|v| v["secret"].as_str().unwrap().to_string()).collect())
    }

    /// Each agent only receives the secrets scoped to it plus the
    /// network-wide ones; a request without agent_ip gets network-wide only.
    #[tokio::test]
    async fn test_agent_secrets_filtered_by_scope() {
        let db = Db::memory_db().await;
        let state = make_state(db.clone());
        let all = issue(state.clone(), "all", None).await;
        let for2 = issue(state.clone(), "for2", Some(vec!["10.0.0.2".into()])).await;
        let for3 = issue(state.clone(), "for3", Some(vec!["10.0.0.3".into(), "10.0.0.2".into()])).await;

        let mut got = secrets_for(state.clone(), r#"{"agent_ip":"10.0.0.2"}"#).await.unwrap();
        got.sort();
        let mut want = vec![all.clone(), for2.clone(), for3.clone()];
        want.sort();
        assert_eq!(got, want);

        let mut got = secrets_for(state.clone(), r#"{"agent_ip":"10.0.0.3"}"#).await.unwrap();
        got.sort();
        let mut want = vec![all.clone(), for3.clone()];
        want.sort();
        assert_eq!(got, want);

        // no identity (old daemon / IP unknown): network-wide only
        let got = secrets_for(state.clone(), "{}").await.unwrap();
        assert_eq!(got, vec![all.clone()]);

        // an agent nobody scoped anything to still gets the network-wide keys
        let got = secrets_for(state.clone(), r#"{"agent_ip":"10.0.0.99"}"#).await.unwrap();
        assert_eq!(got, vec![all.clone()]);
    }

    /// Bad signature is still rejected before any scope logic runs.
    #[tokio::test]
    async fn test_agent_secrets_rejects_bad_signature() {
        let db = Db::memory_db().await;
        let state = make_state(db);
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("X-Report-Sig", axum::http::HeaderValue::from_static("0000000000000000000000000000000000000000000000000000000000000000"));
        let res = handle_agent_secrets(Extension(state), headers, r#"{"agent_ip":"10.0.0.2"}"#.to_string()).await;
        assert_eq!(res.expect_err("bad signature must be rejected").0, StatusCode::FORBIDDEN);
    }
}
