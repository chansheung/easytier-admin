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
use serde::Serialize;

use super::AdminState;
use crate::db::entity;

type HmacSha256 = Hmac<Sha256>;

const SYNC_KEY_INFO: &[u8] = b"agent-secrets-sync";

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
