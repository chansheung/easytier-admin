use axum::{
    Extension,
    http::StatusCode,
    Json,
};
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, EntityTrait as _, QueryFilter as _, Set,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::{AdminState, ApiOk};
use crate::db::entity;

#[derive(Debug, Deserialize)]
pub struct CreateAgentRequest {
    pub name: String,
    pub virtual_ip: String,
    pub description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct DeleteAgentRequest {
    pub id: i32,
}

#[derive(Debug, Deserialize)]
pub struct HeartbeatRequest {
    pub virtual_ip: String,
    pub status: String,
    pub timestamp: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Serialize)]
pub struct AgentEntry {
    pub id: i32,
    pub name: String,
    pub virtual_ip: String,
    pub description: Option<String>,
    pub last_sync_at: Option<String>,
    pub last_sync_status: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize)]
pub struct AgentListResponse {
    pub agents: Vec<AgentEntry>,
}

pub async fn handle_list_agents(
    Extension(state): Extension<AdminState>,
) -> Result<Json<AgentListResponse>, (StatusCode, Json<serde_json::Value>)> {
    let agents = entity::agent_node::Entity::find()
        .all(state.db.orm_db())
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
            )
        })?;

    let list: Vec<AgentEntry> = agents
        .into_iter()
        .map(|a| AgentEntry {
            id: a.id,
            name: a.name,
            virtual_ip: a.virtual_ip,
            description: a.description,
            last_sync_at: a.last_sync_at.map(|t| t.to_rfc3339()),
            last_sync_status: a.last_sync_status,
            created_at: a.created_at.to_rfc3339(),
            updated_at: a.updated_at.to_rfc3339(),
        })
        .collect();

    Ok(Json(AgentListResponse { agents: list }))
}

pub async fn handle_create_agent(
    Extension(state): Extension<AdminState>,
    Json(req): Json<CreateAgentRequest>,
) -> Result<Json<ApiOk>, (StatusCode, Json<serde_json::Value>)> {
    let now = Utc::now().fixed_offset();
    // `description` / `last_sync_at` are declared `.null()` in the agent_nodes
    // migration, but sea-query renders them NOT NULL (the NOT_NULL bit stays
    // set) and SQLite enforces that — see the same note in traffic.rs tests.
    // So always write values: a missing description becomes an empty string
    // (the web UI shows '-' for it), and last_sync_at starts at the
    // registration moment until the first heartbeat overwrites it
    // (last_sync_status stays "unknown" until then).
    let entry = entity::agent_node::ActiveModel {
        name: Set(req.name),
        virtual_ip: Set(req.virtual_ip),
        description: Set(Some(req.description.unwrap_or_default())),
        last_sync_at: Set(Some(now)),
        last_sync_status: Set("unknown".into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };

    entity::agent_node::Entity::insert(entry)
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

pub async fn handle_delete_agent(
    Extension(state): Extension<AdminState>,
    Json(req): Json<DeleteAgentRequest>,
) -> Result<Json<ApiOk>, (StatusCode, Json<serde_json::Value>)> {
    entity::agent_node::Entity::delete_by_id(req.id)
        .exec(state.db.orm_db())
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
            )
        })?;

    tracing::info!("Admin {} deleted agent id={}", state.admin_username, req.id);
    Ok(Json(ApiOk { ok: true }))
}

pub async fn handle_agent_heartbeat(
    Extension(state): Extension<AdminState>,
    Json(req): Json<HeartbeatRequest>,
) -> Result<Json<ApiOk>, (StatusCode, Json<serde_json::Value>)> {
    let agent: entity::agent_node::ActiveModel = entity::agent_node::Entity::find()
        .filter(entity::agent_node::Column::VirtualIp.eq(&req.virtual_ip))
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
            Json(serde_json::json!({"error": "Agent not registered"})),
        ))?
        .into();

    let mut agent = agent;
    agent.last_sync_at = Set(Some(
        req.timestamp
            .unwrap_or_else(|| Utc::now())
            .fixed_offset(),
    ));
    agent.last_sync_status = Set(req.status);
    agent.updated_at = Set(Utc::now().fixed_offset());
    agent
        .update(state.db.orm_db())
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("DB error: {:?}", e)})),
            )
        })?;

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
            traffic_state: None,
            traffic_report_secret: None,
        }
    }

    /// Regression: agent_nodes' `description` / `last_sync_at` columns are
    /// enforced NOT NULL by SQLite (sea-query `.null()` quirk), so creating an
    /// agent without a description used to fail the insert. The web UI omits
    /// `description` whenever the input box is left empty, so the endpoint
    /// must succeed with a defaulted row.
    #[tokio::test]
    async fn test_create_agent_without_description() {
        let db = Db::memory_db().await;

        let Json(ok) = handle_create_agent(
            Extension(make_state(db.clone())),
            Json(CreateAgentRequest {
                name: "agent-none".to_string(),
                virtual_ip: "10.0.0.1".to_string(),
                description: None,
            }),
        )
        .await
        .expect("create without description must succeed");
        assert!(ok.ok);

        // Read back through the list handler: description defaulted to an
        // empty string, last_sync_at populated, status still "unknown".
        let Json(list) = handle_list_agents(Extension(make_state(db.clone())))
            .await
            .unwrap();
        assert_eq!(list.agents.len(), 1, "unexpected list: {:?}", list.agents);
        let a = &list.agents[0];
        assert_eq!(a.name, "agent-none");
        assert_eq!(a.virtual_ip, "10.0.0.1");
        assert_eq!(a.description.as_deref(), Some(""));
        assert!(a.last_sync_at.is_some(), "last_sync_at must be non-NULL");
        assert_eq!(a.last_sync_status, "unknown");

        // Entity-level read-back of the same row.
        let row = entity::agent_node::Entity::find()
            .filter(entity::agent_node::Column::VirtualIp.eq("10.0.0.1"))
            .one(db.orm_db())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.description, Some(String::new()));
        assert!(row.last_sync_at.is_some());
    }

    /// An explicit description keeps flowing through unchanged.
    #[tokio::test]
    async fn test_create_agent_with_description() {
        let db = Db::memory_db().await;

        let Json(ok) = handle_create_agent(
            Extension(make_state(db.clone())),
            Json(CreateAgentRequest {
                name: "agent-desc".to_string(),
                virtual_ip: "10.0.0.2".to_string(),
                description: Some("edge node".to_string()),
            }),
        )
        .await
        .unwrap();
        assert!(ok.ok);

        let Json(list) = handle_list_agents(Extension(make_state(db.clone())))
            .await
            .unwrap();
        assert_eq!(list.agents.len(), 1);
        assert_eq!(list.agents[0].description.as_deref(), Some("edge node"));
    }
}
