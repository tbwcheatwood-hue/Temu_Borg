//! RPC assimilation control API.
//!
//! `start` runs the full pre-flight gate before any node changes state, and
//! answers a refusal with the per-check detail so the console can show what
//! blocked it.

use super::GatewayState;
use crate::control::assimilate::AssimilateRequest;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

pub async fn start_assimilate(
    State(state): State<GatewayState>,
    axum::Json(req): axum::Json<AssimilateRequest>,
) -> Response {
    match state.assimilate.start(req).await {
        Ok(status) => axum::Json(json!({ "status": status })).into_response(),
        Err(refusal) => (
            StatusCode::CONFLICT,
            axum::Json(json!({
                "refused": true,
                "reason": refusal.reason,
                "checks": refusal.checks,
            })),
        )
            .into_response(),
    }
}

pub async fn assimilate_status(State(state): State<GatewayState>) -> Response {
    axum::Json(json!({ "status": state.assimilate.status() })).into_response()
}

pub async fn release_assimilate(State(state): State<GatewayState>) -> Response {
    axum::Json(json!({ "status": state.assimilate.release().await })).into_response()
}
