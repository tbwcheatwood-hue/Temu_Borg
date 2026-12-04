//! Inference gateway routes: `/v1/models`, `/v1/chat/completions`, `/v1/embeddings`, and model loading.

use super::{openai_error, orch_http, GatewayState};
use crate::control::swarm_broker::BrokerError;
use crate::control::SwarmControl;
use crate::data::routing::RouteTarget;
use crate::identity::NodeId;
use crate::llama::LlamaPlan;
use crate::lms::LmsError;
use crate::registry::LoadState;
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use std::net::SocketAddr;
use std::sync::Arc;

pub(super) async fn list_models(State(state): State<GatewayState>) -> axum::Json<serde_json::Value> {
    let local = state.swarm.identity();
    let registry = state.swarm.registry();
    let reg = registry.read().unwrap();
    let models: Vec<serde_json::Value> = reg
        .all()
        .iter()
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "object": "model",
                "owned_by": "lm-swarm",
                "loaded": m.load_state == LoadState::Loaded,
                "node": m.host_node.map(|n| n.to_hex()).unwrap_or_default(),
                "local": m.host_node == Some(local),
                "tool_calling": m.capabilities.tool_calling,
            })
        })
        .collect();
    axum::Json(serde_json::json!({ "object": "list", "data": models }))
}

// ---------------------------------------------------------------------------
// Inference
// ---------------------------------------------------------------------------

/// Counts as an active request for the VRAM broker until the response is done.
struct ActiveRequest {
    swarm: Arc<SwarmControl>,
    node_id: NodeId,
    model: String,
}

impl ActiveRequest {
    fn acquire(swarm: Arc<SwarmControl>, node_id: NodeId, model: String) -> Self {
        swarm.vram_broker().record_active_request(node_id, model.clone());
        Self { swarm, node_id, model }
    }
}

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        self.swarm.vram_broker().release_active_request(self.node_id, &self.model);
    }
}

pub(super) async fn chat_completions(
    State(state): State<GatewayState>,
    axum::extract::Json(mut req): axum::extract::Json<serde_json::Value>,
) -> Response {
    if req.get("agent").and_then(|v| v.as_bool()).unwrap_or(false) {
        return crate::data::agent::run(state, req).await;
    }
    match orch_http::maybe_chat(&state, &mut req).await {
        Ok(Some(response)) => return response,
        Ok(None) => {}
        Err(response) => return response,
    }
    // A client that sent `tools` executes those tools itself. Translate a
    // text-only model reply into OpenAI tool_calls, and do not run them here.
    if crate::tools::harness::client_tool_list(&req).is_some() {
        return crate::tools::harness::handle(state, req).await;
    }
    match chat_completions_inner(&state, &mut req).await {
        Ok(response) => response,
        Err(response) => response,
    }
}

#[allow(clippy::result_large_err)]
async fn chat_completions_inner(
    state: &GatewayState,
    req: &mut serde_json::Value,
) -> Result<Response, Response> {
    // Resolve `swarm/<role>` aliases, then require a model the swarm actually has.
    let requested = req
        .get("model")
        .and_then(|m| m.as_str())
        .filter(|m| !m.is_empty())
        .ok_or_else(|| openai_error(StatusCode::BAD_REQUEST, "missing field `model`").into_response())?
        .to_string();
    let model = match requested.strip_prefix("swarm/") {
        Some(role) => state
            .swarm
            .registry()
            .read()
            .unwrap()
            .candidates_for_role(role)
            .first()
            .map(|m| m.id.clone())
            .ok_or_else(|| {
                openai_error(StatusCode::NOT_FOUND, format!("no model assigned to role {requested}"))
                    .into_response()
            })?,
        None => requested,
    };
    let is_stream = req.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    req["model"] = serde_json::json!(model);

    if let Some(plan) = state.llama.plan_for(&model, &state.swarm) {
        return llama_chat(state, &plan, req, is_stream).await;
    }

    let target = state
        .router
        .route(&model)
        .await
        .map_err(|e| {
            openai_error(StatusCode::INTERNAL_SERVER_ERROR, format!("routing error: {e}")).into_response()
        })?
        .ok_or_else(|| {
            openai_error(StatusCode::NOT_FOUND, format!("no trusted node has model '{model}'")).into_response()
        })?;

    ensure_loaded(state, &target, &model).await?;

    tracing::info!(model = %model, node = %target.node_id, score = target.score, "routing request");

    // SQLite is blocking: keep it off the async worker, and log failures.
    let store = state.swarm.store();
    let (log_model, log_node, log_score, log_reason) =
        (model.clone(), target.node_id, target.score, target.reason.clone());
    tokio::task::spawn_blocking(move || {
        if let Err(e) = store.record_routing_decision(
            &uuid::Uuid::new_v4().to_string(),
            &log_model,
            &log_node,
            log_score,
            &log_reason,
        ) {
            tracing::warn!(error = %e, "failed to record routing decision");
        }
        // Keep the log from growing without bound.
        if let Err(e) = store.prune_routing_log(10_000) {
            tracing::warn!(error = %e, "failed to prune routing log");
        }
    });

    let guard = ActiveRequest::acquire(Arc::clone(&state.swarm), target.node_id, model.clone());
    if is_stream {
        let body = state
            .proxy
            .stream_chat_completion_reporting(&target, req, state.swarm.as_ref())
            .await
            .map_err(gateway_error)?;
        // The guard moves into the stream, so the model counts as serving until
        // the last byte is written or the client goes away.
        let stream = body
            .into_data_stream()
            .map(move |item| {
                let _guard = &guard;
                item
            });
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from_stream(stream))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
    } else {
        // Non-streaming: held across the await below and released on return.
        let value = state
            .proxy
            .chat_completion_reporting(&target, req, state.swarm.as_ref())
            .await
            .map_err(gateway_error)?;
        drop(guard);
        Ok(axum::Json(value).into_response())
    }
}

/// Do not forward upstream error bodies verbatim: they can echo prompt text.
fn gateway_error(e: LmsError) -> Response {
    let status = match e {
        LmsError::ApiError(404, _) => StatusCode::NOT_FOUND,
        LmsError::TimedOut => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::BAD_GATEWAY,
    };
    tracing::warn!(error = %e, "inference proxy failed");
    openai_error(status, "upstream LM Studio request failed").into_response()
}

#[allow(clippy::result_large_err)]
async fn llama_chat(
    state: &GatewayState,
    plan: &LlamaPlan,
    req: &serde_json::Value,
    is_stream: bool,
) -> Result<Response, Response> {
    let argv = plan.argv.as_ref().ok_or_else(|| {
        openai_error(StatusCode::SERVICE_UNAVAILABLE, plan.reason.clone()).into_response()
    })?;
    state.llama.ensure_started(argv).map_err(|e| {
        openai_error(StatusCode::SERVICE_UNAVAILABLE, e).into_response()
    })?;
    let target = RouteTarget {
        node_id: state.swarm.identity(),
        inference_addr: format!("http://127.0.0.1:{}", state.llama.listen_port),
        api_addr: SocketAddr::from(([127, 0, 0, 1], state.llama.listen_port)),
        backup_inference_addrs: Vec::new(),
        backup_api_addrs: Vec::new(),
        selected_endpoint: None,
        model: req.get("model").and_then(|m| m.as_str()).unwrap_or("").to_string(),
        mode: crate::data::routing::RoutingMode::ModelAffinity,
        score: 1.0,
        reason: plan.reason.clone(),
    };
    if is_stream {
        let body = state.proxy.stream_chat_completion(&target, req).await.map_err(gateway_error)?;
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(body)
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
    } else {
        let value = state.proxy.chat_completion(&target, req).await.map_err(gateway_error)?;
        Ok(axum::Json(value).into_response())
    }
}

pub(super) async fn embeddings(
    State(state): State<GatewayState>,
    axum::extract::Json(mut req): axum::extract::Json<serde_json::Value>,
) -> Response {
    let requested = match req.get("model").and_then(|m| m.as_str()).filter(|m| !m.is_empty()) {
        Some(model) => model.to_string(),
        None => return openai_error(StatusCode::BAD_REQUEST, "missing field `model`").into_response(),
    };
    let model = match requested.strip_prefix("swarm/") {
        Some(role) => match state.swarm.registry().read().unwrap().candidates_for_role(role).first().map(|m| m.id.clone()) {
            Some(id) => id,
            None => {
                return openai_error(StatusCode::NOT_FOUND, format!("no model assigned to role {requested}")).into_response()
            }
        },
        None => requested,
    };
    req["model"] = serde_json::json!(model);
    if let Some(plan) = state.llama.plan_for(&model, &state.swarm) {
        let argv = match plan.argv.as_ref() {
            Some(argv) => argv.clone(),
            None => return openai_error(StatusCode::SERVICE_UNAVAILABLE, plan.reason).into_response(),
        };
        if let Err(e) = state.llama.ensure_started(&argv) {
            return openai_error(StatusCode::SERVICE_UNAVAILABLE, e).into_response();
        }
        let target = RouteTarget {
            node_id: state.swarm.identity(),
            inference_addr: format!("http://127.0.0.1:{}", state.llama.listen_port),
            api_addr: SocketAddr::from(([127, 0, 0, 1], state.llama.listen_port)),
            backup_inference_addrs: Vec::new(),
            backup_api_addrs: Vec::new(),
            selected_endpoint: None,
            model: model.clone(),
            mode: crate::data::routing::RoutingMode::ModelAffinity,
            score: 1.0,
            reason: plan.reason,
        };
        return match state.proxy.embeddings(&target, &req).await {
            Ok(value) => axum::Json(value).into_response(),
            Err(e) => gateway_error(e),
        };
    }
    let target = match state.router.route(&model).await {
        Ok(Some(target)) => target,
        Ok(None) => {
            return openai_error(StatusCode::NOT_FOUND, format!("no trusted node has model '{model}'")).into_response()
        }
        Err(e) => return openai_error(StatusCode::INTERNAL_SERVER_ERROR, format!("routing error: {e}")).into_response(),
    };
    if let Err(response) = ensure_loaded(&state, &target, &model).await {
        return response;
    }
    match state
        .proxy
        .embeddings_reporting(&target, &req, state.swarm.as_ref())
        .await
    {
        Ok(value) => axum::Json(value).into_response(),
        Err(e) => gateway_error(e),
    }
}

/// Make sure `model` is loaded on `target`, asking the node's own broker to
/// load it (evicting idle residents) when it is not.
#[allow(clippy::result_large_err)]
pub async fn ensure_loaded(state: &GatewayState, target: &RouteTarget, model: &str) -> Result<(), Response> {
    // The registry's view is refreshed continuously; trust it when it says
    // the model is already resident, otherwise ask the node.
    let known_loaded = state
        .swarm
        .registry()
        .read()
        .unwrap()
        .get(model)
        .map(|m| m.host_node == Some(target.node_id) && m.load_state == LoadState::Loaded)
        .unwrap_or(false);
    if known_loaded {
        return Ok(());
    }
    let mut addrs = Vec::with_capacity(1 + target.backup_api_addrs.len());
    addrs.push(target.api_addr);
    for backup in &target.backup_api_addrs {
        if *backup != target.api_addr {
            addrs.push(*backup);
        }
    }
    let mut last_err = None;
    for (idx, addr) in addrs.iter().enumerate() {
        match state.node_client.ensure_loaded(target.node_id, *addr, model).await {
            Ok(()) => {
                // The tick that refreshes load state may be seconds away.
                let registry = state.swarm.registry();
                let mut reg = registry.write().unwrap();
                if let Some(entry) = reg.get_mut(model) {
                    entry.load_state = LoadState::Loaded;
                    entry.host_node = Some(target.node_id);
                }
                return Ok(());
            }
            Err(e @ BrokerError::Unavailable(_)) if idx + 1 < addrs.len() => {
                state.swarm.record_endpoint_observation(
                    target.node_id,
                    *addr,
                    false,
                    None,
                    None,
                    None,
                    None,
                    Some(e.to_string()),
                );
                last_err = Some(e);
            }
            Err(e) => {
                last_err = Some(e);
                break;
            }
        }
    }
    Err(broker_error(last_err.expect("at least one attempt")))
}

fn broker_error(e: BrokerError) -> Response {
    let status = match &e {
        BrokerError::TimedOut(_) => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    tracing::warn!(error = %e, "could not make model ready on node");
    openai_error(status, format!("model could not be loaded: {e}")).into_response()
}

