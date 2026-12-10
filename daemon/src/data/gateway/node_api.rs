//! Signed node-to-node API handlers (`/api/node/*`).

use super::{api_error, GatewayState};
use crate::auth::NodeRequestAuth;
use crate::control::swarm_broker::{node_status, LoadedModel, NodeStatus, RemoteModel};
use crate::control::vram_broker::{EnsureError, EnsureOutcome};
use crate::identity::NodeId;
use crate::lms::{LmsError, LmsModel};
use crate::registry::LoadState;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

// ---------------------------------------------------------------------------
// Signed node-to-node API (served by every node)
// ---------------------------------------------------------------------------

/// Verify a node's signed request and return the caller and its body. Trust is
/// decided here too: only nodes this node's operator approved may drive its
/// LM Studio instance.
#[allow(clippy::result_large_err)]
pub(crate) async fn authenticated_node_body(
    state: &GatewayState,
    req: Request,
) -> Result<(NodeId, Vec<u8>), Response> {
    let (parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, state.max_body_bytes)
        .await
        .map_err(|_| api_error(StatusCode::PAYLOAD_TOO_LARGE, "body too large or unreadable"))?;
    let auth = NodeRequestAuth::parse(&parts.headers)
        .map_err(|e| api_error(StatusCode::UNAUTHORIZED, e.to_string()))?;
    auth.verify(parts.method.as_str(), parts.uri.path(), &bytes, &state.nonces)
        .map_err(|e| api_error(StatusCode::UNAUTHORIZED, e.to_string()))?;
    if !state.swarm.is_trusted_node(&auth.node_id) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            format!("node {} is not trusted by this node", auth.node_id),
        ));
    }
    Ok((auth.node_id, bytes.to_vec()))
}

#[allow(clippy::result_large_err)]
fn json_body(bytes: &[u8]) -> Result<serde_json::Value, Response> {
    serde_json::from_slice(bytes)
        .map_err(|_| api_error(StatusCode::BAD_REQUEST, "body must be JSON"))
}

#[allow(clippy::result_large_err)]
pub(super) fn model_field(body: &serde_json::Value) -> Result<String, Response> {
    body.get("model")
        .and_then(|m| m.as_str())
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "body must be {\"model\": \"<identifier>\"}"))
}

/// Map a broker refusal to the HTTP status the calling gateway expects.
fn ensure_error_response(e: EnsureError) -> Response {
    let status = match &e {
        EnsureError::Busy(_) | EnsureError::ModelLocked(_) | EnsureError::CooldownActive { .. } => {
            StatusCode::CONFLICT
        }
        EnsureError::DoesNotFit { .. }
        | EnsureError::TooLargeForNode { .. }
        | EnsureError::UnknownSize(_)
        | EnsureError::VramFloorBreached { .. } => {
            StatusCode::from_u16(node_status::VRAM).unwrap_or(StatusCode::INSUFFICIENT_STORAGE)
        }
        EnsureError::Lms(LmsError::TimedOut) => {
            StatusCode::from_u16(node_status::TIMEOUT).unwrap_or(StatusCode::GATEWAY_TIMEOUT)
        }
        EnsureError::Lms(LmsError::ModelNotFound(_)) => StatusCode::NOT_FOUND,
        EnsureError::Lms(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    tracing::warn!(error = %e, "refusing to load model");
    api_error(status, e.to_string())
}

pub(super) async fn node_trust_handler(State(state): State<GatewayState>, req: Request) -> Response {
    let (caller, _) = match authenticated_node_body(&state, req).await {
        Ok(ok) => ok,
        Err(response) => return response,
    };
    axum::Json(serde_json::json!({
        "trusts_caller": state.swarm.is_trusted_node(&caller),
    }))
    .into_response()
}

pub(super) async fn node_status_handler(State(state): State<GatewayState>, req: Request) -> Response {
    let me = state.swarm.identity();
    let (_, _) = match authenticated_node_body(&state, req).await {
        Ok(ok) => ok,
        Err(response) => return response,
    };
    let lms_status = match state.lms.status().await {
        Ok(status) => status,
        Err(e) => {
            tracing::debug!(error = %e, "lms status unavailable; reporting hardware and inventory only");
            crate::lms::LmsStatus::default()
        }
    };
    let backend_online = matches!(
        tokio::time::timeout(
            std::time::Duration::from_millis(800),
            state.lms.server_running(),
        )
        .await,
        Ok(Ok(true))
    );
    let active: std::collections::HashMap<String, u32> = state
        .swarm
        .vram_broker()
        .active_requests_on(me)
        .into_iter()
        .collect();
    let snapshot = state.hardware.snapshot().await;
    let gpus = snapshot.gpus.clone();
    // Report the card with the most free bytes, not the biggest card. On a
    // host with two equal cards the largest-by-total pick is arbitrary, and a
    // peer reading the busy one would be told the node is full.
    let (vram_total_bytes, vram_used) = gpus
        .iter()
        .filter(|gpu| gpu.vram_total_bytes.is_some())
        .max_by_key(|gpu| gpu.vram_total_bytes.unwrap_or(0).saturating_sub(gpu.vram_used_bytes.unwrap_or(0)))
        .map(|gpu| (gpu.vram_total_bytes.unwrap_or(0), gpu.vram_used_bytes.unwrap_or(0)))
        .unwrap_or((0, 0));
    let loaded_ids: Vec<String> = if lms_status.models_loaded.is_empty() {
        state
            .swarm
            .registry()
            .read()
            .unwrap()
            .models_on_node(&me)
            .iter()
            .filter(|model| model.load_state == LoadState::Loaded)
            .map(|model| model.id.clone())
            .collect()
    } else {
        lms_status.models_loaded.clone()
    };
    let models: Vec<RemoteModel> = state
        .swarm
        .registry()
        .read()
        .unwrap()
        .models_on_node(&me)
        .iter()
        .map(|model| RemoteModel {
            identifier: model.id.clone(),
            size_bytes: model.memory_requirement_bytes,
        })
        .collect();
    let info = state.swarm.node_info(&me);
    let mut capabilities = vec!["gateway".to_string(), "node-api".to_string(), "chat".to_string(), "embeddings".to_string()];
    if !models.is_empty() || !loaded_ids.is_empty() {
        capabilities.push("inference".into());
    }
    if info.as_ref().is_some_and(|node| node.rpc_port != 0) {
        capabilities.push("llama-rpc".into());
    }
    let status = NodeStatus {
        node_id: me.to_hex(),
        models_loaded: loaded_ids
            .into_iter()
            .map(|identifier| LoadedModel {
                active_requests: active.get(&identifier).copied().unwrap_or(0),
                identifier,
            })
            .collect(),
        vram_total_bytes,
        vram_available_bytes: vram_total_bytes.saturating_sub(vram_used),
        hostname: info.as_ref().map(|node| node.hostname.clone()).unwrap_or_default(),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        cpu_cores: info.as_ref().and_then(|node| node.cpu_cores),
        cpu_utilization_percent: snapshot.cpu_utilization_percent,
        ram_total_bytes: snapshot.ram_total_bytes,
        ram_available_bytes: snapshot.ram_available_bytes,
        gpus,
        models,
        capabilities,
        draining: info.as_ref().is_some_and(|node| node.draining),
        lock_loaded_model: info.as_ref().is_some_and(|node| node.lock_loaded_model),
        pinned_models: info.as_ref().map(|node| node.pinned_models.clone()).unwrap_or_default(),
        tailscale_ip: info.as_ref().and_then(|node| node.tailscale_ip.clone()),
        roles: info.as_ref().map(|node| node.roles.clone()).unwrap_or_default(),
        mcp_tools: state.mcp_router.local_tools(),
        is_coordinator: state.swarm.is_coordinator(),
        backend_status: if backend_online { "online" } else { "offline" }.into(),
    };
    axum::Json(status).into_response()
}

pub(super) async fn node_models_handler(State(state): State<GatewayState>, req: Request) -> Response {
    let (_, _) = match authenticated_node_body(&state, req).await {
        Ok(ok) => ok,
        Err(response) => return response,
    };
    let models: Vec<LmsModel> = match state.lms.list_models().await {
        Ok(models) => models,
        Err(e) => return api_error(StatusCode::SERVICE_UNAVAILABLE, format!("lms ls failed: {e}")),
    };
    axum::Json(serde_json::json!({
        "models": models
            .iter()
            .map(|m| serde_json::json!({ "identifier": m.identifier, "size_bytes": m.size_bytes }))
            .collect::<Vec<_>>(),
    }))
    .into_response()
}

/// Load a model on this node. Only idle residents are evicted; a busy one
/// makes this answer 409 so the caller can report it rather than wait.
pub(super) async fn node_load_handler(State(state): State<GatewayState>, req: Request) -> Response {
    let me = state.swarm.identity();
    let (_, body) = match authenticated_node_body(&state, req).await {
        Ok(ok) => ok,
        Err(response) => return response,
    };
    let body = match json_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let model = match model_field(&body) {
        Ok(model) => model,
        Err(response) => return response,
    };
    let outcome = state
        .swarm
        .vram_broker()
        .ensure_model(me, &model, state.lms.as_ref(), state.hardware.as_ref())
        .await;
    match outcome {
        Ok(outcome) => {
            // Reflect the result in the local registry right away.
            let registry = state.swarm.registry();
            let mut reg = registry.write().unwrap();
            match &outcome {
                EnsureOutcome::Loaded { evicted } => {
                    if let Some(entry) = reg.get_mut(&model) {
                        entry.load_state = LoadState::Loaded;
                    }
                    for evicted in evicted {
                        if let Some(entry) = reg.get_mut(evicted) {
                            entry.load_state = LoadState::Unloaded;
                        }
                    }
                }
                EnsureOutcome::AlreadyLoaded => {}
            }
            drop(reg);
            let evicted = match outcome {
                EnsureOutcome::Loaded { evicted } => evicted,
                EnsureOutcome::AlreadyLoaded => Vec::new(),
            };
            axum::Json(serde_json::json!({ "loaded": model, "evicted": evicted })).into_response()
        }
        Err(e) => ensure_error_response(e),
    }
}

/// Unload a model on this node. Refused (409) while it is serving requests.
pub(super) async fn node_unload_handler(State(state): State<GatewayState>, req: Request) -> Response {
    let me = state.swarm.identity();
    let (_, body) = match authenticated_node_body(&state, req).await {
        Ok(ok) => ok,
        Err(response) => return response,
    };
    let body = match json_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let model = match model_field(&body) {
        Ok(model) => model,
        Err(response) => return response,
    };
    match state
        .swarm
        .vram_broker()
        .unload_model(me, &model, state.lms.as_ref())
        .await
    {
        Ok(()) => {
            let registry = state.swarm.registry();
            let mut reg = registry.write().unwrap();
            if let Some(entry) = reg.get_mut(&model) {
                entry.load_state = LoadState::Unloaded;
            }
            drop(reg);
            axum::Json(serde_json::json!({ "unloaded": model })).into_response()
        }
        Err(e) => ensure_error_response(e),
    }
}

