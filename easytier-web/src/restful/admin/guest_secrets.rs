use axum::{
    Extension,
    http::StatusCode,
    Json,
};
use chrono::{Duration, Utc};
use ring::rand::{SecureRandom, SystemRandom};
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait, ConnectionTrait as _, EntityTrait, QueryFilter, Set,
};
use serde::{Deserialize, Serialize};

use super::{AdminState, ApiOk};
use crate::db::entity;

#[derive(Debug, Deserialize)]
pub struct CreateSecretRequest {
    pub name: String,
    /// server-generated random secret when omitted
    #[serde(default)]
    pub secret: Option<String>,
    /// guest virtual IP; automatically whitelisted (hostname left unbound)
    #[serde(default)]
    pub virtual_ip: Option<String>,
    pub max_use_hours: i64,
}

#[derive(Debug, Serialize)]
pub struct SecretInfo {
    pub id: i32,
    pub name: String,
    pub secret: String,
    pub created_by: String,
    pub is_active: bool,
    pub expires_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Serialize)]
pub struct SecretListResponse {
    pub secrets: Vec<SecretInfo>,
}

#[derive(Debug, Deserialize)]
pub struct DeleteSecretRequest {
    pub id: i32,
}

fn generate_secret() -> String {
    const CHARSET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghjkmnpqrstuvwxyz23456789";
    let mut buf = [0u8; 24];
    SystemRandom::new().fill(&mut buf).expect("system rng");
    buf.iter()
        .map(|b| CHARSET[(*b as usize) % CHARSET.len()] as char)
        .collect()
}

pub async fn handle_list_secrets(
    Extension(state): Extension<AdminState>,
) -> Result<Json<SecretListResponse>, (StatusCode, Json<serde_json::Value>)> {
    let secrets = entity::network_secrets::Entity::find()
        .all(state.db.orm_db())
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
            )
        })?;

    let list: Vec<SecretInfo> = secrets
        .into_iter()
        .map(|s| SecretInfo {
            id: s.id,
            name: s.name,
            secret: s.secret,
            created_by: s.created_by,
            is_active: s.is_active,
            expires_at: s.expires_at.map(|t| t.to_rfc3339()),
            created_at: s.created_at.to_rfc3339(),
        })
        .collect();

    Ok(Json(SecretListResponse { secrets: list }))
}

pub async fn handle_create_secret(
    Extension(state): Extension<AdminState>,
    Json(req): Json<CreateSecretRequest>,
) -> Result<Json<SecretInfo>, (StatusCode, Json<serde_json::Value>)> {
    // The name is synced into the whitelist row's comment, so a blank one
    // must be rejected up front: a direct REST call with an empty string
    // would otherwise blank out an existing comment.
    if req.name.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "name must not be empty"})),
        ));
    }

    let now = Utc::now().fixed_offset();
    let expires_at = if req.max_use_hours < 0 {
        now + Duration::hours(876000) // ~100 years
    } else {
        now + Duration::hours(req.max_use_hours)
    };

    let secret_str = req.secret.clone().unwrap_or_else(generate_secret);

    let secret = entity::network_secrets::ActiveModel {
        name: Set(req.name.clone()),
        secret: Set(secret_str.clone()),
        created_by: Set(state.admin_username.clone()),
        is_active: Set(true),
        expires_at: Set(Some(expires_at)),
        created_at: Set(now),
        ..Default::default()
    };

    let inserted = entity::network_secrets::Entity::insert(secret)
        .exec(state.db.orm_db())
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
            )
        })?;

    // Whitelist the guest IP with an unbound hostname: the whitelist
    // enforcement on admin/agents would otherwise kill the guest connection.
    // If the IP already has a row, clear any stale hostname binding so the
    // guest's own hostname claim is not rejected. The row's comment is kept
    // in sync with the guest's name so the whitelist/quota views show who
    // the guest is instead of a generic marker.
    if let Some(ip) = req.virtual_ip.as_deref().filter(|s| !s.is_empty()) {
        let existing = entity::ip_whitelist::Entity::find()
            .filter(entity::ip_whitelist::Column::Ip.eq(ip))
            .one(state.db.orm_db())
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
                )
            })?;

        match existing {
            Some(row) => {
                let mut row: entity::ip_whitelist::ActiveModel = row.into();
                row.hostname = Set(None);
                row.comment = Set(Some(req.name.clone()));
                row.network_secret_id = Set(Some(inserted.last_insert_id as i64));
                row.update(state.db.orm_db()).await.map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
                    )
                })?;
            }
            None => {
                let entry = entity::ip_whitelist::ActiveModel {
                    ip: Set(ip.to_string()),
                    comment: Set(Some(req.name.clone())),
                    hostname: Set(None),
                    network_secret_id: Set(Some(inserted.last_insert_id as i64)),
                    created_by: Set(state.admin_username.clone()),
                    created_at: Set(now),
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
            }
        }
    }

    Ok(Json(SecretInfo {
        id: inserted.last_insert_id,
        name: req.name,
        secret: secret_str,
        created_by: state.admin_username.clone(),
        is_active: true,
        expires_at: Some(expires_at.to_rfc3339()),
        created_at: now.to_rfc3339(),
    }))
}

#[derive(Debug, Serialize)]
pub struct CleanExpiredResponse {
    pub ok: bool,
    pub deleted: u64,
}

pub async fn handle_clean_expired_secrets(
    Extension(state): Extension<AdminState>,
) -> Result<Json<CleanExpiredResponse>, (StatusCode, Json<serde_json::Value>)> {
    // julianday() accepts both the RFC3339 ('T') timestamps written by the API
    // and the SQLite (' ') timestamps inserted manually, unlike a plain string
    // comparison (same trap as the entrypoint expiry filter).
    let stmt = sea_orm::Statement::from_string(
        state.db.orm_db().get_database_backend(),
        "DELETE FROM network_secrets WHERE expires_at IS NOT NULL AND julianday(expires_at) <= julianday('now')".to_owned(),
    );
    let result = state.db.orm_db().execute(stmt).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
        )
    })?;
    let deleted = result.rows_affected();
    tracing::info!(
        "Admin {} cleaned {} expired network secrets",
        state.admin_username,
        deleted
    );
    Ok(Json(CleanExpiredResponse { ok: true, deleted }))
}

pub async fn handle_delete_secret(
    Extension(state): Extension<AdminState>,
    Json(req): Json<DeleteSecretRequest>,
) -> Result<Json<ApiOk>, (StatusCode, Json<serde_json::Value>)> {
    entity::network_secrets::Entity::delete_by_id(req.id)
        .exec(state.db.orm_db())
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
            )
        })?;

    tracing::info!("Admin {} deleted network secret id={}", state.admin_username, req.id);
    // existing guest connections are torn down within ~30s by the core's
    // identity revalidation loop once the export/entrypoint drops this secret
    Ok(Json(ApiOk { ok: true }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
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

    async fn whitelist_row(db: &Db, ip: &str) -> Option<entity::ip_whitelist::Model> {
        entity::ip_whitelist::Entity::find()
            .filter(entity::ip_whitelist::Column::Ip.eq(ip))
            .one(db.orm_db())
            .await
            .unwrap()
    }

    async fn create_secret(state: AdminState, name: &str, virtual_ip: &str) -> SecretInfo {
        handle_create_secret(
            Extension(state),
            Json(CreateSecretRequest {
                name: name.to_string(),
                secret: None,
                virtual_ip: Some(virtual_ip.to_string()),
                max_use_hours: 24,
            }),
        )
        .await
        .unwrap()
        .0
    }

    /// Issuing a guest secret with a fresh IP creates the whitelist row with
    /// the guest's name as comment (no more hardcoded "guest secret").
    #[tokio::test]
    async fn test_create_secret_new_row_comment_is_name() {
        let db = Db::memory_db().await;
        let state = make_state(db.clone());

        let secret = create_secret(state, "曹家辉", "10.0.210.21").await;

        let wl = whitelist_row(&db, "10.0.210.21").await.unwrap();
        assert_eq!(wl.comment.as_deref(), Some("曹家辉"));
        assert!(wl.hostname.is_none(), "guest rows keep hostname unbound");
        assert_eq!(wl.network_secret_id, Some(secret.id as i64));
    }

    /// Issuing a guest secret for an IP that already has a whitelist row
    /// updates that row: comment synced to the name, stale hostname binding
    /// cleared, linked to the new secret (still exactly one row for the IP).
    #[tokio::test]
    async fn test_create_secret_updates_existing_row_comment() {
        let db = Db::memory_db().await;
        // Pre-existing row with the old hardcoded marker and a stale
        // hostname binding — the production shape this replaces.
        entity::ip_whitelist::ActiveModel {
            ip: Set("10.0.210.21".to_string()),
            comment: Set(Some("guest secret".to_string())),
            hostname: Set(Some("old-pc".to_string())),
            network_secret_id: Set(None),
            created_by: Set("admin".to_string()),
            created_at: Set(Utc::now().fixed_offset()),
            ..Default::default()
        }
        .insert(db.orm_db())
        .await
        .unwrap();

        let state = make_state(db.clone());
        let secret = create_secret(state, "曹家辉", "10.0.210.21").await;

        let wl = whitelist_row(&db, "10.0.210.21").await.unwrap();
        assert_eq!(wl.comment.as_deref(), Some("曹家辉"));
        assert!(wl.hostname.is_none(), "stale hostname binding must be cleared");
        assert_eq!(wl.network_secret_id, Some(secret.id as i64));

        let rows = entity::ip_whitelist::Entity::find()
            .filter(entity::ip_whitelist::Column::Ip.eq("10.0.210.21"))
            .all(db.orm_db())
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "existing row must be updated, not duplicated");
    }

    /// A blank name (empty or whitespace-only) is rejected with 400 before
    /// any DB write: a direct REST call must not be able to blank out an
    /// existing whitelist row's comment, since the name is synced into it.
    #[tokio::test]
    async fn test_create_secret_rejects_blank_name() {
        let db = Db::memory_db().await;
        // A row with a manually written comment — must survive the rejected
        // create untouched.
        entity::ip_whitelist::ActiveModel {
            ip: Set("10.0.210.21".to_string()),
            comment: Set(Some("手动备注".to_string())),
            hostname: Set(None),
            network_secret_id: Set(None),
            created_by: Set("admin".to_string()),
            created_at: Set(Utc::now().fixed_offset()),
            ..Default::default()
        }
        .insert(db.orm_db())
        .await
        .unwrap();

        let state = make_state(db.clone());
        for blank in ["", "   "] {
            let res = handle_create_secret(
                Extension(state.clone()),
                Json(CreateSecretRequest {
                    name: blank.to_string(),
                    secret: None,
                    virtual_ip: Some("10.0.210.21".to_string()),
                    max_use_hours: 24,
                }),
            )
            .await;
            let (status, body) = res.expect_err("blank name must be rejected");
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(body.0.get("error").is_some(), "error body: {:?}", body.0);
        }

        // The whitelist comment was not blanked...
        let wl = whitelist_row(&db, "10.0.210.21").await.unwrap();
        assert_eq!(wl.comment.as_deref(), Some("手动备注"));
        // ...and no secret row was created either.
        let secrets = entity::network_secrets::Entity::find()
            .all(db.orm_db())
            .await
            .unwrap();
        assert!(secrets.is_empty(), "rejected create must not insert a secret");
    }
}
