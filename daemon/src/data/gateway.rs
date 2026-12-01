//! Data plane: OpenAI-compatible gateway HTTP server.
//!
//! Routes incoming chat-completion requests to the best swarm node, makes
//! sure the requested model is loaded there (through the node's own VRAM
//! broker, over the signed node-to-node API), and proxies the response back.
//!
//! Three authentication schemes meet here:
//! - `/v1/*`: bearer API key (`GatewayAuth`).
//! - `/api/nodes/*`: bearer admin key (operator API).
//! - `/api/node/*`: Ed25519-signed requests from nodes this node trusts.

use crate::auth::{NodeRequestAuth, NonceCache};
use crate::control::swarm_broker::{node_status, BrokerError, LoadedModel, NodeClient, NodeStatus};
use crate::control::vram_broker::{EnsureError, EnsureOutcome};
use crate::control::SwarmControl;
use crate::data::routing::RouteTarget;
use crate::data::streaming::ProxyClient;
use crate::hardware::traits::HardwareAdapter;
use crate::identity::{GatewayAuth, NodeId, TrustState};
use crate::lms::{LmsAdapter, LmsError, LmsModel};
use crate::registry::LoadState;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router as AxumRouter;
use futures_util::StreamExt;
use std::sync::Arc;
use std::time::Duration;
use tower_http::trace::TraceLayer;

/// Error shape used for every API under `/api` except `/v1`.
pub fn api_error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        axum::Json(serde_json::json!({
            "error": {"message": message.into(), "type": "gateway_error", "code": status.as_u16()}
        })),
    )
        .into_response()
}

/// OpenAI-style error for `/v1`.
fn openai_error(status: StatusCode, message: impl Into<String>) -> (StatusCode, axum::Json<serde_json::Value>) {
    (
        status,
        axum::Json(serde_json::json!({
            "error": {"message": message.into(), "type": "invalid_request_error", "code": status.as_u16()}
        })),
    )
}

/// Shared gateway state, assembled by `run()`.
#[derive(Clone)]
pub struct GatewayState {
    pub swarm: Arc<SwarmControl>,
    pub router: Arc<crate::data::routing::Router>,
    pub proxy: Arc<ProxyClient>,
    pub node_client: Arc<NodeClient>,
    pub lms: Arc<dyn LmsAdapter>,
    pub hardware: Arc<dyn HardwareAdapter>,
    pub auth: Arc<GatewayAuth>,
    pub max_body_bytes: usize,
    pub request_timeout: Duration,
    pub nonces: Arc<NonceCache>,
}

/// Build the Axum router for the OpenAI-compatible gateway.
pub fn app(state: GatewayState) -> AxumRouter {
    let v1: AxumRouter<GatewayState> = AxumRouter::new()
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .layer(axum::middleware::from_fn_with_state(state.clone(), require_api_key));
    let admin: AxumRouter<GatewayState> = AxumRouter::new()
        .route("/api/nodes", get(list_nodes))
        .route("/api/nodes/{node_id}/trust", post(set_node_trust))
        .layer(axum::middleware::from_fn_with_state(state.clone(), require_admin_key));
    // `/api/node/*` authenticates by signature inside each handler.
    let node_api: AxumRouter<GatewayState> = AxumRouter::new()
        .route("/api/node/status", get(node_status_handler))
        .route("/api/node/models", get(node_models_handler))
        .route("/api/node/models/load", post(node_load_handler))
        .route("/api/node/models/unload", post(node_unload_handler));
    AxumRouter::new()
        .route("/", get(root_redirect))
        .route("/health", get(health))
        .merge(v1)
        .merge(admin)
        .merge(node_api)
        .layer(DefaultBodyLimit::max(state.max_body_bytes))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Key-authenticated surfaces
// ---------------------------------------------------------------------------

fn bearer(req: &Request) -> Option<&str> {
    req.headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(str::trim)
}

/// Bearer check for `/v1`. `/health` stays open.
async fn require_api_key(State(state): State<GatewayState>, req: Request, next: Next) -> Response {
    if state.auth.check_api_key(bearer(&req)) {
        return next.run(req).await;
    }
    openai_error(StatusCode::UNAUTHORIZED, "invalid or missing API key").into_response()
}

/// Admin-key check for the operator API.
async fn require_admin_key(State(state): State<GatewayState>, req: Request, next: Next) -> Response {
    if state.auth.check_admin_key(bearer(&req)) {
        return next.run(req).await;
    }
    api_error(StatusCode::UNAUTHORIZED, "invalid or missing admin API key")
}

async fn root_redirect() -> axum::response::Redirect {
    axum::response::Redirect::to("/health")
}

async fn health(State(state): State<GatewayState>) -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({
        "status": "ok",
        "service": "lm-swarm-gateway",
        "endpoint": "/v1",
        "node_id": state.swarm.identity().to_hex(),
    }))
}

async fn list_models(State(state): State<GatewayState>) -> axum::Json<serde_json::Value> {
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
            })
        })
        .collect();
    axum::Json(serde_json::json!({ "object": "list", "data": models }))
}

/// Nodes this gateway knows about, for the operator.
async fn list_nodes(State(state): State<GatewayState>) -> Response {
    let nodes: Vec<serde_json::Value> = state.swarm.all_nodes().iter().map(node_json).collect();
    axum::Json(serde_json::json!({ "nodes": nodes })).into_response()
}

fn node_json(n: &crate::control::NodeInfo) -> serde_json::Value {
    serde_json::json!({
        "node_id": n.node_id.to_hex(),
        "name": n.name,
        "address": n.address.to_string(),
        "api_port": n.api_port,
        "trust": format!("{:?}", n.trust).to_lowercase(),
        "online": n.online,
        "healthy": n.is_healthy(),
    })
}

/// Approve (`trusted`) or revoke (`revoked`) a peer. Persisted; a revoked
/// peer's beacons are ignored and it can no longer sign node API requests.
async fn set_node_trust(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Ok(id) = NodeId::try_from(node_id.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters");
    };
    if id == state.swarm.identity() {
        return api_error(StatusCode::BAD_REQUEST, "cannot change the trust of this node itself");
    }
    if state.swarm.node_info(&id).is_none() {
        return api_error(
            StatusCode::NOT_FOUND,
            format!("unknown peer {id}; it has not been discovered yet"),
        );
    }
    let trust = match body.get("trust").and_then(|t| t.as_str()) {
        Some("trusted") => TrustState::Trusted,
        Some("revoked") => TrustState::Revoked,
        Some(other) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!("unknown trust state '{other}'; use \"trusted\" or \"revoked\""),
            )
        }
        None => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "body must be {\"trust\": \"trusted\"} or {\"trust\": \"revoked\"}",
            )
        }
    };
    state.swarm.set_trust(id, trust);
    axum::Json(serde_json::json!({
        "node_id": id.to_hex(),
        "trust": format!("{trust:?}").to_lowercase(),
    }))
    .into_response()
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

async fn chat_completions(
    State(state): State<GatewayState>,
    axum::extract::Json(mut req): axum::extract::Json<serde_json::Value>,
) -> Response {
    match chat_completions_inner(&state, &mut req).await {
        Ok(response) => response,
        Err(response) => response,
    }
}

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
            .stream_chat_completion(&target, req)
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
        let value = state.proxy.chat_completion(&target, req).await.map_err(gateway_error)?;
        drop(guard);
        Ok(axum::Json(value).into_response())
    }
}

/// Do not forward upstream error bodies verbatim: they can echo prompt text.
fn gateway_error(e: LmsError) -> Response {
    let status = match e {
        LmsError::ApiError(code, _) if code == 404 => StatusCode::NOT_FOUND,
        LmsError::TimedOut => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::BAD_GATEWAY,
    };
    tracing::warn!(error = %e, "inference proxy failed");
    openai_error(status, "upstream LM Studio request failed").into_response()
}

/// Make sure `model` is loaded on `target`, asking the node's own broker to
/// load it (evicting idle residents) when it is not.
async fn ensure_loaded(state: &GatewayState, target: &RouteTarget, model: &str) -> Result<(), Response> {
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
    match state.node_client.ensure_loaded(target.node_id, target.api_addr, model).await {
        Ok(()) => {
            // The tick that refreshes load state may be seconds away.
            let registry = state.swarm.registry();
            let mut reg = registry.write().unwrap();
            if let Some(entry) = reg.get_mut(model) {
                entry.load_state = LoadState::Loaded;
                entry.host_node = Some(target.node_id);
            }
            Ok(())
        }
        Err(e) => Err(broker_error(e)),
    }
}

fn broker_error(e: BrokerError) -> Response {
    let status = match &e {
        BrokerError::TimedOut(_) => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    tracing::warn!(error = %e, "could not make model ready on node");
    openai_error(status, format!("model could not be loaded: {e}")).into_response()
}

// ---------------------------------------------------------------------------
// Signed node-to-node API (served by every node)
// ---------------------------------------------------------------------------

/// Verify a node's signed request and return the caller and its body. Trust is
/// decided here too: only nodes this node's operator approved may drive its
/// LM Studio instance.
async fn authenticated_node_body(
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

fn json_body(bytes: &[u8]) -> Result<serde_json::Value, Response> {
    serde_json::from_slice(bytes)
        .map_err(|_| api_error(StatusCode::BAD_REQUEST, "body must be JSON"))
}

fn model_field(body: &serde_json::Value) -> Result<String, Response> {
    body.get("model")
        .and_then(|m| m.as_str())
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .ok_or_else(|| api_error(StatusCode::BAD_REQUEST, "body must be {\"model\": \"<identifier>\"}"))
}

/// Map a broker refusal to the HTTP status the calling gateway expects.
fn ensure_error_response(e: EnsureError) -> Response {
    let status = match &e {
        EnsureError::Busy(_) => StatusCode::CONFLICT,
        EnsureError::DoesNotFit { .. } | EnsureError::TooLargeForNode { .. } | EnsureError::UnknownSize(_) => {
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

async fn node_status_handler(State(state): State<GatewayState>, req: Request) -> Response {
    let me = state.swarm.identity();
    let (_, _) = match authenticated_node_body(&state, req).await {
        Ok(ok) => ok,
        Err(response) => return response,
    };
    let status = match state.lms.status().await {
        Ok(status) => status,
        Err(e) => return api_error(StatusCode::SERVICE_UNAVAILABLE, format!("lms status failed: {e}")),
    };
    let active: std::collections::HashMap<String, u32> = state
        .swarm
        .vram_broker()
        .active_requests_on(me)
        .into_iter()
        .collect();
    let gpus = state.hardware.snapshot().await.gpus;
    let (vram_total_bytes, vram_used) = gpus
        .iter()
        .max_by_key(|g| g.vram_total_bytes.unwrap_or(0))
        .map(|g| (g.vram_total_bytes.unwrap_or(0), g.vram_used_bytes.unwrap_or(0)))
        .unwrap_or((0, 0));
    let status = NodeStatus {
        node_id: me.to_hex(),
        models_loaded: status
            .models_loaded
            .into_iter()
            .map(|identifier| LoadedModel {
                active_requests: active.get(&identifier).copied().unwrap_or(0),
                identifier,
            })
            .collect(),
        vram_total_bytes,
        vram_available_bytes: vram_total_bytes.saturating_sub(vram_used),
    };
    axum::Json(status).into_response()
}

async fn node_models_handler(State(state): State<GatewayState>, req: Request) -> Response {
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
async fn node_load_handler(State(state): State<GatewayState>, req: Request) -> Response {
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
async fn node_unload_handler(State(state): State<GatewayState>, req: Request) -> Response {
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;

    #[test]
    fn openai_errors_are_json_with_code() {
        let (status, body) = openai_error(StatusCode::NOT_FOUND, "nope");
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body.0["error"]["message"], "nope");
        assert_eq!(body.0["error"]["code"], 404);
    }

    #[test]
    fn model_field_requires_a_non_empty_string() {
        assert_eq!(model_field(&serde_json::json!({ "model": "m" })).unwrap(), "m");
        assert!(model_field(&serde_json::json!({ "model": "" })).is_err());
        assert!(model_field(&serde_json::json!({ "model": 7 })).is_err());
        assert!(model_field(&serde_json::json!({})).is_err());
    }

    #[test]
    fn bearer_token_is_extracted_and_trimmed() {
        let mut req = Request::new(Body::empty());
        assert_eq!(bearer(&req), None);
        req.headers_mut().insert(
            header::AUTHORIZATION,
            header::HeaderValue::from_static("Bearer  abc  "),
        );
        assert_eq!(bearer(&req), Some("abc"));
    }
}
