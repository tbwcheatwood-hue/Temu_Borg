//! REST surface for configured external MCP upstreams.
//!
//! Routes are registered by `data::gateway::mod`; these handlers only read and
//! refresh the router's `UpstreamManager`.

use crate::data::gateway::GatewayState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

/// `GET /api/mcp/upstreams`
pub(super) async fn list_upstreams(State(state): State<GatewayState>) -> Response {
    let node_id = state.swarm.identity().to_hex();
    let upstreams = state
        .mcp_router
        .upstreams()
        .map(|manager| manager.statuses())
        .unwrap_or_default();
    Json(json!({"node_id": node_id, "upstreams": upstreams})).into_response()
}

/// `POST /api/mcp/upstreams/{name}/refresh`
pub(super) async fn refresh_upstream(
    Path(name): Path<String>,
    State(state): State<GatewayState>,
) -> Response {
    let Some(manager) = state.mcp_router.upstreams() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": "no external MCP upstreams are configured", "status": 404}})),
        )
            .into_response();
    };
    match manager.refresh(&name).await {
        Ok(status) => Json(json!({"upstream": status})).into_response(),
        Err(err) if err.kind == "not_found" => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": err.message, "status": 404}})),
        )
            .into_response(),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": {"message": err.message, "status": err.exit_code()}})),
        )
            .into_response(),
    }
}
