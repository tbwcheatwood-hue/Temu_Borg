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
use crate::control::swarm_broker::{node_status, BrokerError, LoadedModel, NodeClient, NodeStatus, RemoteModel};
use crate::control::vram_broker::{EnsureError, EnsureOutcome};
use crate::control::SwarmControl;
use crate::data::limit::RateLimiter;
use crate::data::routing::RouteTarget;
use crate::data::streaming::ProxyClient;
use crate::discovery::{peer_from_verified_beacon, Beacon};
use crate::hardware::traits::{HardwareAdapter, LinkClass};
use crate::identity::{GatewayAuth, NodeId, TrustState};
use crate::ide::{fs, terminal};
use crate::llama::{child_reusable, model_path_allowed, plan, LlamaBins, LlamaPlan, RpcPeer};
use crate::lms::{LmsAdapter, LmsError, LmsModel};
use crate::registry::LoadState;
use crate::telemetry::TelemetryHub;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router as AxumRouter;
use futures_util::StreamExt;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower_http::trace::TraceLayer;

#[path = "orch_http.rs"]
mod orch_http;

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

/// Error shape used for `/api` responses that carry a machine-readable failure category.
pub fn api_error_with_category(status: StatusCode, category: &str, message: impl Into<String>) -> Response {
    (
        status,
        axum::Json(serde_json::json!({
            "error": {
                "message": message.into(),
                "type": "gateway_error",
                "category": category,
                "code": status.as_u16()
            }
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
    pub telemetry: Arc<TelemetryHub>,
    pub tools: Arc<crate::tools::ToolService>,
    pub limiter: Arc<RateLimiter>,
    pub probe_limiter: Arc<RateLimiter>,
    pub beacon: Arc<dyn Fn() -> Option<Beacon> + Send + Sync>,
    pub llama: Arc<LlamaRuntime>,
    pub orchestrator: Arc<crate::orchestrator::Orchestrator>,
    pub ide_workspace: PathBuf,
    pub ide_allow_remote: bool,
}

/// Optional llama.cpp process. Absent binaries leave this idle.
pub struct LlamaRuntime {
    pub enabled: bool,
    pub bins: LlamaBins,
    pub listen_port: u16,
    pub draft: Option<PathBuf>,
    pub model_dir: Option<PathBuf>,
    pub benefit_tps: Mutex<Option<f64>>,
    child: Mutex<Option<std::process::Child>>,
    started_argv: Mutex<Option<Vec<String>>>,
}

impl LlamaRuntime {
    pub fn new(
        enabled: bool,
        bins: LlamaBins,
        listen_port: u16,
        draft: Option<PathBuf>,
        model_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            enabled,
            bins,
            listen_port,
            draft,
            model_dir,
            benefit_tps: Mutex::new(None),
            child: Mutex::new(None),
            started_argv: Mutex::new(None),
        }
    }

    /// `None` when this request should stay on LM Studio.
    ///
    /// A missing binary, a missing file, or a path outside `model_dir` does not
    /// take over the request. The caller keeps the LM Studio route.
    pub fn plan_for(&self, model: &str, swarm: &SwarmControl) -> Option<LlamaPlan> {
        if !self.enabled || !model.ends_with(".gguf") {
            return None;
        }
        if !model_path_allowed(self.model_dir.as_deref(), std::path::Path::new(model)) {
            return None;
        }
        let peers: Vec<RpcPeer> = swarm
            .all_nodes()
            .into_iter()
            .filter(|n| {
                n.rpc_port != 0
                    && n.node_id != swarm.identity()
                    && !n.suspended
                    && n.accepting_workloads
                    && n.connection_state == crate::control::ConnectionState::Connected
            })
            .map(|n| RpcPeer {
                addr: SocketAddr::new(n.address, n.rpc_port),
                trust: n.trust,
            })
            .collect();
        let benefit = *self.benefit_tps.lock().unwrap();
        let planned = plan(
            &self.bins,
            std::path::Path::new(model),
            self.draft.as_deref(),
            benefit,
            self.listen_port,
            &peers,
        );
        planned.argv.is_some().then_some(planned)
    }

    pub fn ensure_started(&self, argv: &[String]) -> Result<(), String> {
        let mut child = self.child.lock().unwrap();
        let mut started = self.started_argv.lock().unwrap();
        if let Some(existing) = child.as_mut() {
            let alive = existing.try_wait().ok().flatten().is_none();
            if alive && child_reusable(started.as_deref(), argv) {
                return Ok(());
            }
            if alive {
                let _ = existing.kill();
                let _ = existing.wait();
            }
        }
        let mut cmd = crate::llama::command(argv).ok_or_else(|| "empty llama-server command".to_string())?;
        let spawned = cmd
            .spawn()
            .map_err(|e| format!("failed to start llama-server: {e}"))?;
        *child = Some(spawned);
        *started = Some(argv.to_vec());
        Ok(())
    }
}

impl Drop for LlamaRuntime {
    fn drop(&mut self) {
        if let Some(child) = self.child.lock().unwrap().as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Build the Axum router for the OpenAI-compatible gateway.
pub fn app(state: GatewayState) -> AxumRouter {
    let v1: AxumRouter<GatewayState> = AxumRouter::new()
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/agent/completions", post(crate::data::agent::handle))
        .route("/v1/workspace/{name}", get(crate::data::agent::workspace_png))
        .route("/v1/ollama/models", get(crate::data::agent::ollama_models))
        .route("/v1/embeddings", post(embeddings))
        .route("/orchestrator/status", get(orch_http::status))
        .route("/orchestrator/agents", get(orch_http::agents))
        .route("/orchestrator/workflows", get(orch_http::list_workflows))
        .route("/orchestrator/tasks", post(orch_http::submit_task))
        .route("/orchestrator/tasks/{id}", get(orch_http::get_task))
        .route("/orchestrator/tasks/{id}/cancel", post(orch_http::cancel_task))
        .route("/orchestrator/consensus/{id}", get(orch_http::consensus))
        .route("/orchestrator/circuit-breakers", get(orch_http::circuit_breakers))
        .route("/orchestrator/gpus", get(orch_http::gpus))
        .route("/orchestrator/metrics", get(orch_http::metrics))
        .layer(axum::middleware::from_fn_with_state(state.clone(), rate_limit))
        .layer(axum::middleware::from_fn_with_state(state.clone(), require_api_key));
    let admin: AxumRouter<GatewayState> = AxumRouter::new()
        .route("/api/nodes", get(list_nodes))
        .route("/api/nodes/add", post(add_node))
        .route("/api/nodes/{node_id}", get(get_node).delete(remove_node))
        .route("/api/nodes/{node_id}/trust", post(set_node_trust))
        .route("/api/nodes/{node_id}/connect", post(connect_node))
        .route("/api/nodes/{node_id}/disconnect", post(disconnect_node))
        .route("/api/nodes/{node_id}/reconnect", post(reconnect_node))
        .route("/api/nodes/{node_id}/endpoints", post(add_node_endpoint))
        .route("/api/nodes/{node_id}/workloads", post(set_node_workloads))
        .route("/api/network/diagnostics", get(network_diagnostics))
        .route("/api/roles", post(set_role))
        .route("/api/roles/{role}", axum::routing::delete(delete_role))
        .route("/api/scheduling", get(get_scheduling).post(set_scheduling))
        .route("/api/tools", get(list_tools).post(register_tool))
        .route("/api/tools/{id}/execute", post(execute_tool))
        .route("/api/tools/capabilities", get(crate::data::agent::list_capabilities).post(crate::data::agent::set_capability))
        .layer(axum::middleware::from_fn_with_state(state.clone(), require_admin_key))
        .layer(axum::middleware::from_fn_with_state(state.clone(), require_allowed_origin));
    // IDE surface: restricted to loopback (127.0.0.1 / ::1) unless
    // `ide.allow_remote = true`. The file explorer requires the admin key;
    // the terminal authenticates on the first WebSocket frame (admin key).
    let ide_fs = fs::router().layer(axum::middleware::from_fn_with_state(state.clone(), require_admin_key));
    let ide = AxumRouter::new()
        .nest("/api/fs", ide_fs)
        .merge(terminal::router())
        .layer(axum::middleware::from_fn_with_state(state.clone(), require_ide_loopback));
    // `/api/node/identity` and `/api/node/probe` are unauthenticated, like a beacon.
    // The other `/api/node/*` routes authenticate by signature inside each handler.
    let node_api: AxumRouter<GatewayState> = AxumRouter::new()
        .route("/api/node/identity", get(node_identity))
        .route("/api/node/probe", post(probe_sink))
        .route("/api/node/status", get(node_status_handler))
        .route("/api/node/trust", get(node_trust_handler))
        .route("/api/node/models", get(node_models_handler))
        .route("/api/node/models/load", post(node_load_handler))
        .route("/api/node/models/unload", post(node_unload_handler));
    AxumRouter::new()
        .route("/", get(root_redirect))
        .route("/health", get(health))
        .route("/telemetry", get(telemetry_ws))
        .merge(v1)
        .merge(admin)
        .merge(node_api)
        .merge(ide)
        .layer(DefaultBodyLimit::max(state.max_body_bytes))
        .layer(
            TraceLayer::new_for_http().make_span_with(|request: &axum::http::Request<_>| {
                tracing::info_span!(
                    "request",
                    method = %request.method(),
                    path = %request.uri().path(),
                )
            }),
        )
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

/// Reject browser cross-origin admin requests from public/non-local origins.
async fn require_allowed_origin(req: Request, next: Next) -> Response {
    let origin = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok());
    if !crate::data::orchestrate::origin_allowed(origin, host) {
        return api_error(StatusCode::FORBIDDEN, "cross-origin admin request blocked");
    }
    next.run(req).await
}

pub(crate) fn check_ide_access(
    allow_remote: bool,
    peer_ip: Option<std::net::IpAddr>,
    origin: Option<&str>,
    host: Option<&str>,
) -> Result<(), &'static str> {
    if !allow_remote {
        if !peer_ip.is_some_and(crate::data::orchestrate::is_loopback_peer) {
            return Err("IDE endpoints are restricted to loopback (127.0.0.1 / ::1); set ide.allow_remote = true or LM_SWARM_IDE_ALLOW_REMOTE=true to enable remote access");
        }
        if !crate::data::orchestrate::is_loopback_origin(origin) {
            return Err("IDE origin must be loopback");
        }
    } else if !crate::data::orchestrate::origin_allowed(origin, host) {
        return Err("cross-origin IDE request blocked");
    }
    Ok(())
}

/// Restrict `/api/fs/*` and `/api/terminal` to loopback peers unless `ide.allow_remote` is enabled.
async fn require_ide_loopback(State(state): State<GatewayState>, req: Request, next: Next) -> Response {
    let origin = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok());
    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    if let Err(message) = check_ide_access(state.ide_allow_remote, peer_ip, origin, host) {
        return api_error(StatusCode::FORBIDDEN, message);
    }
    next.run(req).await
}

/// `/v1` limiter. Off when `rate_limit_rps` is 0. Runs before the upstream call.
async fn rate_limit(State(state): State<GatewayState>, req: Request, next: Next) -> Response {
    if state.limiter.rps() == 0 {
        return next.run(req).await;
    }
    let ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    match ip {
        Some(ip) if state.limiter.allow(ip) => next.run(req).await,
        _ => openai_error(StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded").into_response(),
    }
}

async fn telemetry_ws(
    ws: WebSocketUpgrade,
    headers: axum::http::HeaderMap,
    State(state): State<GatewayState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let origin = headers.get(header::ORIGIN).and_then(|value| value.to_str().ok());
    let host = headers.get(header::HOST).and_then(|value| value.to_str().ok());
    if !crate::data::orchestrate::origin_allowed(origin, host) {
        return openai_error(StatusCode::FORBIDDEN, "websocket origin is not local").into_response();
    }
    // The key is not accepted in the URL. A query string is written into access logs.
    if q.contains_key("api_key") {
        return openai_error(
            StatusCode::UNAUTHORIZED,
            "send the API key as the first websocket message",
        )
        .into_response();
    }
    let auth = Arc::clone(&state.auth);
    ws.on_upgrade(move |socket| telemetry_socket(socket, state.telemetry.clone(), state.swarm.clone(), auth))
}

/// First text frame when auth is on: `{"api_key":"..."}`. Anything else is refused.
pub fn parse_telemetry_auth(text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let key = value.get("api_key")?.as_str()?.trim();
    (!key.is_empty()).then(|| key.to_string())
}

async fn telemetry_socket(
    mut socket: WebSocket,
    hub: Arc<TelemetryHub>,
    swarm: Arc<SwarmControl>,
    auth: Arc<GatewayAuth>,
) {
    if auth.enabled {
        let key = match tokio::time::timeout(Duration::from_secs(5), socket.recv()).await {
            Ok(Some(Ok(Message::Text(text)))) => parse_telemetry_auth(&text),
            _ => None,
        };
        if !auth.check_api_key(key.as_deref()) {
            let _ = socket.send(Message::Close(None)).await;
            return;
        }
    }
    if let Some(sample) = hub.latest().or_else(|| {
        swarm.node_info(&swarm.identity()).and_then(|n| n.hardware).map(|hw| {
            crate::telemetry::hardware_sample(swarm.identity(), hw, None)
        })
    }) {
        let text = serde_json::to_string(&sample).unwrap_or_default();
        if socket.send(Message::Text(text.into())).await.is_err() {
            return;
        }
    }
    let mut rx = hub.subscribe();
    loop {
        let sample = match rx.recv().await {
            Ok(sample) => sample,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        };
        let text = match serde_json::to_string(&sample) {
            Ok(text) => text,
            Err(_) => continue,
        };
        if socket.send(Message::Text(text.into())).await.is_err() {
            break;
        }
    }
}

async fn node_identity(State(state): State<GatewayState>) -> Response {
    match (state.beacon)() {
        Some(beacon) => axum::Json(beacon).into_response(),
        None => api_error(StatusCode::SERVICE_UNAVAILABLE, "node identity is not available"),
    }
}

/// The link probe is unauthenticated, so it is smaller and slower than `/v1`.
pub const PROBE_MAX_BYTES: usize = 1024 * 1024;
pub const PROBE_RPS: u32 = 2;

/// Count a body without keeping it. `Err` when it grows past `max`.
pub async fn count_discarded(body: Body, max: usize) -> Result<usize, &'static str> {
    let mut stream = body.into_data_stream();
    let mut count = 0usize;
    while let Some(frame) = stream.next().await {
        let frame = frame.map_err(|_| "stream read error")?;
        count = count.saturating_add(frame.len());
        if count > max {
            return Err("probe body exceeds limit");
        }
    }
    Ok(count)
}

/// Byte sink for the link probe. The body is counted and discarded, never echoed.
async fn probe_sink(
    State(state): State<GatewayState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Body,
) -> Response {
    if !state.probe_limiter.allow(peer.ip()) {
        return api_error(StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded");
    }
    match count_discarded(body, PROBE_MAX_BYTES).await {
        Ok(bytes) => axum::Json(serde_json::json!({ "bytes": bytes })).into_response(),
        Err(msg) => api_error(StatusCode::PAYLOAD_TOO_LARGE, msg),
    }
}

async fn set_role(
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let role = body.get("role").and_then(|r| r.as_str()).map(str::trim).unwrap_or("");
    let model = body.get("model").and_then(|m| m.as_str()).map(str::trim).unwrap_or("");
    if role.is_empty() || role.contains('/') || model.is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "body must be {\"role\":\"coder\",\"model\":\"<model id>\"}");
    }
    let registry = state.swarm.registry();
    let mut reg = registry.write().unwrap();
    match reg.assign_role(role, model) {
        Ok(()) => {
            // Persist after the in-memory change so a failed write is visible
            // and does not leave the two sources disagreeing silently.
            if let Err(e) = state.swarm.store().set_model_role(role, Some(model)) {
                tracing::error!("role assignment was not saved: {e}");
            }
            axum::Json(serde_json::json!({ "role": role, "model": model })).into_response()
        }
        Err(message) => api_error(StatusCode::NOT_FOUND, message),
    }
}

async fn delete_role(State(state): State<GatewayState>, Path(role): Path<String>) -> Response {
    state.swarm.registry().write().unwrap().clear_role(&role);
    if let Err(e) = state.swarm.store().set_model_role(&role, None) {
        tracing::error!("role removal was not saved: {e}");
    }
    axum::Json(serde_json::json!({ "cleared": role })).into_response()
}

/// Active scheduling profile and the hardware weights for every profile.
async fn get_scheduling(State(state): State<GatewayState>) -> Response {
    let active = state.swarm.scheduler().profile();
    axum::Json(serde_json::json!({
        "active": active.as_str(),
        "profiles": crate::control::scheduler::SchedulingEngine::catalog(),
    }))
    .into_response()
}

async fn set_scheduling(
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let name = body.get("profile").and_then(|p| p.as_str()).unwrap_or("").trim();
    let Some(profile) = crate::config::SchedulingProfile::from_name(name) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "profile must be performance-first, lowest-latency, balanced, vram-conservation, model-affinity, or manual",
        );
    };
    if let Err(message) = state.swarm.set_scheduling_profile(profile) {
        tracing::error!("scheduling profile was not saved: {message}");
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, "could not save the scheduling profile");
    }
    axum::Json(serde_json::json!({ "profile": profile.as_str() })).into_response()
}

async fn root_redirect() -> axum::response::Redirect {
    axum::response::Redirect::to("/health")
}

async fn health(State(state): State<GatewayState>) -> axum::Json<serde_json::Value> {
    let identity = state.swarm.identity();
    let hardware = state.swarm.node_info(&identity).and_then(|node| node.hardware);
    axum::Json(serde_json::json!({
        "status": "ok",
        "service": "lm-swarm-gateway",
        "endpoint": "/v1",
        "node_id": identity.to_hex(),
        "thermal": thermal_body(hardware.as_ref()),
    }))
}

/// Temperatures and fan speeds for the top bar. Missing sensors stay null.
fn thermal_body(hw: Option<&crate::hardware::traits::HardwareSnapshot>) -> serde_json::Value {
    let Some(hw) = hw else {
        return serde_json::json!({
            "cpu_temperature_c": null,
            "cpu_fan_rpm": null,
            "gpus": [],
        });
    };
    let gpus: Vec<serde_json::Value> = hw
        .gpus
        .iter()
        .map(|gpu| {
            serde_json::json!({
                "index": gpu.index,
                "name": gpu.name,
                "temperature_c": gpu.temperature_c,
                "fan_speed_percent": gpu.fan_speed_percent,
                "utilization_percent": gpu.utilization_percent,
                "vram_total_bytes": gpu.vram_total_bytes,
                "vram_used_bytes": gpu.vram_used_bytes,
            })
        })
        .collect();
    serde_json::json!({
        "cpu_temperature_c": hw.cpu_temperature_c,
        "cpu_fan_rpm": hw.cpu_fan_rpm,
        "gpus": gpus,
    })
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
                "tool_calling": m.capabilities.tool_calling,
            })
        })
        .collect();
    axum::Json(serde_json::json!({ "object": "list", "data": models }))
}

/// Nodes this gateway knows about, for the operator.
async fn list_nodes(State(state): State<GatewayState>) -> Response {
    let nodes: Vec<serde_json::Value> = state.swarm.all_nodes().iter().map(|n| node_json(&state.swarm, n)).collect();
    axum::Json(serde_json::json!({ "nodes": nodes })).into_response()
}

async fn get_node(State(state): State<GatewayState>, Path(node_id): Path<String>) -> Response {
    let Ok(id) = NodeId::try_from(node_id.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters");
    };
    match state.swarm.node_info(&id) {
        Some(node) => axum::Json(node_json(&state.swarm, &node)).into_response(),
        None => api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}")),
    }
}

fn node_json(swarm: &SwarmControl, n: &crate::control::NodeInfo) -> serde_json::Value {
    let models: Vec<serde_json::Value> = swarm
        .registry()
        .read()
        .unwrap()
        .models_on_node(&n.node_id)
        .iter()
        .map(|model| {
            serde_json::json!({
                "id": model.id,
                "loaded": model.load_state == LoadState::Loaded,
                "memory_bytes": model.memory_requirement_bytes,
            })
        })
        .collect();
    let mut capabilities = vec!["gateway".to_string(), "node-api".to_string()];
    if n.inference_port != 0 {
        capabilities.push("inference".into());
    }
    if n.rpc_port != 0 {
        capabilities.push("llama-rpc".into());
    }
    if !models.is_empty() {
        capabilities.push("models".into());
    }
    let inference_port = if n.inference_port == 0 { 1234 } else { n.inference_port };
    let inference_url = if n.address.is_unspecified() {
        serde_json::Value::Null
    } else if n.node_id == swarm.identity() {
        serde_json::Value::String(format!("http://127.0.0.1:{inference_port}"))
    } else {
        serde_json::Value::String(crate::discovery::format_http_origin(n.address, inference_port))
    };
    let link_quality = n
        .active_link_metrics()
        .filter(|m| m.sample_count > 0)
        .map(|m| serde_json::json!({
            "rtt_ms": m.rtt_ms,
            "min_rtt_ms": m.min_rtt_ms,
            "max_rtt_ms": m.max_rtt_ms,
            "jitter_ms": m.jitter_ms,
            "packet_loss_ratio": m.packet_loss_ratio,
            "connect_time_ms": m.connect_time_ms,
            "heartbeat_rtt_ms": m.heartbeat_rtt_ms,
            "throughput_mbps": m.throughput_mbps,
            "stability_score": m.stability_score,
            "availability_ratio": m.availability_ratio,
            "quality_score": m.quality_score,
            "quality_tier": m.quality_tier,
            "sample_count": m.sample_count,
            "last_measured": m.last_measured_unix,
        }));
    let endpoints: Vec<serde_json::Value> = n
        .endpoints
        .iter()
        .map(|ep| serde_json::json!({
            "address": ep.address.to_string(),
            "api_port": ep.api_port,
            "inference_port": ep.inference_port,
            "rpc_port": ep.rpc_port,
            "interface": ep.interface,
            "network_type": ep.network_type,
            "source": ep.source,
            "trust": ep.trust,
            "active": n.active_endpoint == Some(ep.socket_addr()),
            "last_seen": ep.last_seen_unix,
            "metrics": (ep.metrics.sample_count > 0).then(|| serde_json::json!({
                "rtt_ms": ep.metrics.rtt_ms,
                "jitter_ms": ep.metrics.jitter_ms,
                "packet_loss_ratio": ep.metrics.packet_loss_ratio,
                "throughput_mbps": ep.metrics.throughput_mbps,
                "stability_score": ep.metrics.stability_score,
                "availability_ratio": ep.metrics.availability_ratio,
                "quality_score": ep.metrics.quality_score,
                "quality_tier": ep.metrics.quality_tier,
                "link_class": ep.metrics.link_class.to_string(),
                "consecutive_failures": ep.metrics.consecutive_failures,
            })),
        }))
        .collect();
    let is_self = n.node_id == swarm.identity();
    let (display_address, bind_addr_value, lan_ips, tailscale_ips) = if is_self {
        let bind_addr = swarm.config().gateway.bind_addr;
        let bind_str = bind_addr.to_string();
        if bind_addr.ip().is_unspecified() {
            let reachable = crate::discovery::local_reachable_addresses();
            let preferred = reachable
                .lan_ips
                .first()
                .or_else(|| reachable.tailscale_ips.first())
                .cloned()
                .unwrap_or_else(|| n.address.to_string());
            (preferred, serde_json::Value::String(bind_str), reachable.lan_ips, reachable.tailscale_ips)
        } else if bind_addr.ip().is_loopback() {
            (bind_addr.ip().to_string(), serde_json::Value::String(bind_str), Vec::new(), Vec::new())
        } else if crate::discovery::is_tailscale_ip(bind_addr.ip()) {
            let ip_str = bind_addr.ip().to_string();
            (ip_str.clone(), serde_json::Value::String(bind_str), Vec::new(), vec![ip_str])
        } else {
            let ip_str = bind_addr.ip().to_string();
            (ip_str.clone(), serde_json::Value::String(bind_str), vec![ip_str], Vec::new())
        }
    } else {
        (n.address.to_string(), serde_json::Value::Null, Vec::new(), Vec::new())
    };
    let hw = n.hardware.as_ref();
    serde_json::json!({
        "node_id": n.node_id.to_hex(),
        "name": n.name,
        "hostname": n.hostname,
        "self": is_self,
        "address": display_address,
        "bind_addr": bind_addr_value,
        "lan_ips": lan_ips,
        "tailscale_ips": tailscale_ips,
        "api_port": n.api_port,
        "os": n.os,
        "arch": n.arch,
        "trust": format!("{:?}", n.trust).to_lowercase(),
        "connection_state": format!("{:?}", n.connection_state).to_lowercase(),
        "availability": n.availability,
        "accepting_workloads": n.accepting_workloads,
        "active_endpoint": n.active_endpoint.map(|sa| sa.to_string()),
        "suspended": n.suspended,
        "online": n.online,
        "healthy": n.is_healthy(),
        "execution_ready": swarm.execution_ready(&n.node_id),
        "cpu_cores": n.cpu_cores,
        "cpu_utilization_percent": hw.and_then(|hw| hw.cpu_utilization_percent),
        "ram_total_bytes": hw.and_then(|hw| hw.ram_total_bytes),
        "ram_available_bytes": hw.and_then(|hw| hw.ram_available_bytes),
        "vram_total_bytes": hw.and_then(|hw| hw.gpus.iter().filter_map(|g| g.vram_total_bytes).max()),
        "vram_used_bytes": hw.and_then(|hw| {
            hw.gpus.iter().max_by_key(|g| g.vram_total_bytes.unwrap_or(0)).and_then(|g| g.vram_used_bytes)
        }),
        "gpus": hw.map(|hw| {
            hw.gpus.iter().map(|gpu| serde_json::json!({
                "index": gpu.index,
                "name": gpu.name,
                "uuid": gpu.uuid,
                "vendor": gpu.vendor.to_string(),
                "vram_total_bytes": gpu.vram_total_bytes,
                "vram_used_bytes": gpu.vram_used_bytes,
                "utilization_percent": gpu.utilization_percent,
                "temperature_c": gpu.temperature_c,
            })).collect::<Vec<_>>()
        }).unwrap_or_default(),
        "models": models,
        "capabilities": capabilities,
        "inference_url": inference_url,
        "link_class": n.link.as_ref().filter(|l| l.error.is_none()).map(|l| link_class_name(l.class)),
        "link_quality": link_quality,
        "endpoints": endpoints,
        "rpc_port": n.rpc_port,
        "last_seen": n.last_seen_unix,
        "last_heartbeat": n.last_heartbeat_unix,
        "last_error": n.last_error,
        "pending_address": n.pending_address.map(|(addr, _, _)| addr.to_string()),
        "pending_api_port": n.pending_address.map(|(_, port, _)| port),
    })
}

fn link_class_name(class: LinkClass) -> &'static str {
    match class {
        LinkClass::TenGbE => "10GbE",
        LinkClass::G2_5 => "2.5GbE",
        LinkClass::GigE => "1GbE",
        LinkClass::Wifi => "Wi-Fi",
        LinkClass::Other => "other",
    }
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
    if body.get("accept_move").and_then(|v| v.as_bool()).unwrap_or(false)
        && !state.swarm.accept_pending_address(id)
    {
        return api_error(StatusCode::CONFLICT, "no address change is waiting for this peer");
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

fn probe_error_rank(category: &str) -> u8 {
    match category {
        "auth_mismatch" => 4,
        "connection_refused" => 3,
        "connection_timed_out" => 2,
        "invalid_response" => 1,
        _ => 0,
    }
}

async fn probe_peer_candidates(
    state: &GatewayState,
    allowed: Vec<SocketAddr>,
    display_target: &str,
) -> Result<(SocketAddr, Beacon), crate::control::swarm_broker::PeerProbeError> {
    let mut best_err: Option<crate::control::swarm_broker::PeerProbeError> = None;
    for candidate in allowed {
        match state.node_client.fetch_identity_classified(candidate, display_target).await {
            Ok(beacon) => return Ok((candidate, beacon)),
            Err(err) => {
                let replace = best_err
                    .as_ref()
                    .is_none_or(|prev| probe_error_rank(err.category) > probe_error_rank(prev.category));
                if replace {
                    best_err = Some(err);
                }
            }
        }
    }
    Err(best_err.unwrap_or_else(|| crate::control::swarm_broker::PeerProbeError {
        category: "unreachable",
        status: 502,
        message: format!("Could not reach {display_target}."),
    }))
}

/// Manually add a peer by its gateway address (`host:port` or `ip:port`). The gateway calls
/// `GET /api/node/identity` on the target to obtain its signed beacon, then
/// registers it through the same discovery path used by UDP beacons. Trust is
/// not granted automatically: the peer appears with `unknown` trust until an
/// operator approves it via `/api/nodes/{id}/trust`.
async fn add_node(
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let address = match body.get("address").and_then(|a| a.as_str()) {
        Some(a) if !a.trim().is_empty() => a.trim(),
        _ => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "body must be {\"address\": \"host:port\"}",
            )
        }
    };
    let parsed = match crate::config::parse_manual_peer(address) {
        Ok(p) => p,
        Err(e) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!("invalid address '{address}': {e}"),
            )
        }
    };
    let resolved = match parsed.resolve().await {
        Ok(addrs) => addrs,
        Err(_) => {
            return api_error_with_category(
                StatusCode::BAD_GATEWAY,
                "dns_error",
                format!("Could not resolve hostname '{address}' — check DNS or MagicDNS spelling."),
            )
        }
    };
    let allowed: Vec<SocketAddr> = resolved
        .into_iter()
        .filter(|sa| state.swarm.subnet_filter().allows_ip(sa.ip()))
        .collect();
    if allowed.is_empty() {
        return api_error_with_category(
            StatusCode::FORBIDDEN,
            "subnet_denied",
            "Peer address is outside authorized local/Tailscale subnets.",
        );
    }

    let (addr, beacon) = match probe_peer_candidates(&state, allowed, address).await {
        Ok(res) => res,
        Err(err) => {
            let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_GATEWAY);
            return api_error_with_category(status, err.category, err.message);
        }
    };
    let Some(mut peer) = peer_from_verified_beacon(&beacon, addr.ip()) else {
        return api_error_with_category(
            StatusCode::UNAUTHORIZED,
            "auth_mismatch",
            "Peer identity failed signature verification — verify pairing/trust.",
        );
    };
    // The port we connected to is the gateway, even if the beacon names another one.
    peer.api_port = addr.port();
    peer.source = crate::link::DiscoverySource::Manual;
    if peer.node_id == state.swarm.identity() {
        return api_error(StatusCode::BAD_REQUEST, "cannot add this node itself");
    }
    let probe_target = state
        .swarm
        .handle_discovery_event(crate::discovery::DiscoveryEvent::PeerDiscovered(peer.clone()));
    if let Some((id, probe_addr)) = probe_target {
        let swarm = Arc::clone(&state.swarm);
        let timeout = Duration::from_millis(state.swarm.config().discovery.probe_timeout_ms);
        tokio::spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                crate::link::TcpLinkProber::new(timeout).probe_lightweight(id, probe_addr)
            })
            .await;
            if let Ok(result) = res {
                swarm.record_endpoint_probe(id, probe_addr, result);
            }
        });
    }
    match state.swarm.node_info(&peer.node_id) {
        Some(n) => axum::Json(node_json(&state.swarm, &n)).into_response(),
        None => api_error(StatusCode::FORBIDDEN, "peer was not registered; it may be revoked"),
    }
}

/// Register and verify an additional network endpoint for an existing peer.
async fn add_node_endpoint(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Some(id) = known_peer(&state, &node_id) else {
        return unknown_peer(&node_id);
    };
    if id == state.swarm.identity() {
        return api_error(StatusCode::BAD_REQUEST, "cannot add endpoint to this node itself");
    }
    let address = match body.get("address").and_then(|a| a.as_str()) {
        Some(a) if !a.trim().is_empty() => a.trim(),
        _ => return api_error(StatusCode::BAD_REQUEST, "body must be {\"address\": \"host:port\"}"),
    };
    let parsed = match crate::config::parse_manual_peer(address) {
        Ok(p) => p,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, format!("invalid address '{address}': {e}")),
    };
    let resolved = match parsed.resolve().await {
        Ok(addrs) => addrs,
        Err(_) => {
            return api_error_with_category(
                StatusCode::BAD_GATEWAY,
                "dns_error",
                format!("Could not resolve hostname '{address}' — check DNS or MagicDNS spelling."),
            )
        }
    };
    let allowed: Vec<SocketAddr> = resolved
        .into_iter()
        .filter(|sa| state.swarm.subnet_filter().allows_ip(sa.ip()))
        .collect();
    if allowed.is_empty() {
        return api_error_with_category(
            StatusCode::FORBIDDEN,
            "subnet_denied",
            "Peer address is outside authorized local/Tailscale subnets.",
        );
    }
    let (addr, beacon) = match probe_peer_candidates(&state, allowed, address).await {
        Ok(res) => res,
        Err(err) => {
            let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_GATEWAY);
            return api_error_with_category(status, err.category, err.message);
        }
    };
    let Some(verified) = peer_from_verified_beacon(&beacon, addr.ip()) else {
        return api_error_with_category(
            StatusCode::UNAUTHORIZED,
            "auth_mismatch",
            "Peer identity failed signature verification — verify pairing/trust.",
        );
    };
    if verified.node_id != id {
        return api_error(
            StatusCode::CONFLICT,
            format!("endpoint belongs to {} rather than {id}", verified.node_id),
        );
    }
    let local_ifaces = crate::discovery::enumerate_interfaces();
    let (iface, net_type) = crate::discovery::classify_remote_ip(addr.ip(), &local_ifaces);
    state.swarm.register_verified_endpoint(
        id,
        addr.ip(),
        addr.port(),
        verified.inference_port,
        verified.rpc_port,
        iface,
        net_type,
        crate::link::DiscoverySource::Manual,
    );
    let timeout = Duration::from_millis(state.swarm.config().discovery.probe_timeout_ms);
    if let Ok(probe_res) = tokio::task::spawn_blocking(move || {
        crate::link::TcpLinkProber::new(timeout).probe_lightweight(id, addr)
    })
    .await
    {
        state.swarm.record_endpoint_probe(id, addr, probe_res);
    }
    node_response(&state, id)
}

/// Mark whether a connected node is accepting new workloads.
async fn set_node_workloads(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Some(id) = known_peer(&state, &node_id) else {
        return unknown_peer(&node_id);
    };
    let Some(accepting) = body.get("accepting_workloads").and_then(|v| v.as_bool()) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "body must be {\"accepting_workloads\": true|false}",
        );
    };
    if !state.swarm.set_accepting_workloads(id, accepting) {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    }
    node_response(&state, id)
}

/// Live network interface, discovery, ARP (when enabled), and multi-path diagnostics.
async fn network_diagnostics(State(state): State<GatewayState>) -> Response {
    let interfaces = crate::discovery::enumerate_interfaces();
    let diagnostics = state
        .swarm
        .diagnostics()
        .read()
        .map(|d| d.clone())
        .unwrap_or_default();
    let arp_neighbors = if state.swarm.config().discovery.enable_arp_awareness {
        crate::discovery::read_arp_neighbors(state.swarm.subnet_filter())
    } else {
        Vec::new()
    };
    let peers: Vec<serde_json::Value> = state
        .swarm
        .all_nodes()
        .into_iter()
        .filter(|n| n.node_id != state.swarm.identity())
        .map(|n| serde_json::json!({
            "node_id": n.node_id.to_hex(),
            "name": n.name,
            "availability": n.availability,
            "connection_state": format!("{:?}", n.connection_state).to_lowercase(),
            "active_endpoint": n.active_endpoint.map(|sa| sa.to_string()),
            "endpoint_count": n.endpoints.len(),
            "link_quality": n.active_link_metrics().filter(|m| m.sample_count > 0),
        }))
        .collect();
    axum::Json(serde_json::json!({
        "interfaces": interfaces,
        "discovery": diagnostics,
        "arp_neighbors": arp_neighbors,
        "peers": peers,
    }))
    .into_response()
}

/// Approve a discovered peer and probe it. Trust is still an operator action.
async fn connect_node(State(state): State<GatewayState>, Path(node_id): Path<String>) -> Response {
    let Some(id) = known_peer(&state, &node_id) else {
        return unknown_peer(&node_id);
    };
    if id == state.swarm.identity() {
        return api_error(StatusCode::BAD_REQUEST, "this node is already connected");
    }
    state.swarm.prepare_reconnect(id);
    if let Some(node) = state.swarm.node_info(&id)
        && !SwarmControl::is_routable_trust(node.trust)
    {
        state.swarm.set_trust(id, TrustState::Trusted);
    }
    probe_now(&state, id).await;
    node_response(&state, id)
}

/// Stop routing to a peer without deleting it or revoking trust.
async fn disconnect_node(State(state): State<GatewayState>, Path(node_id): Path<String>) -> Response {
    let Some(id) = known_peer(&state, &node_id) else {
        return unknown_peer(&node_id);
    };
    if id == state.swarm.identity() {
        return api_error(StatusCode::BAD_REQUEST, "cannot disconnect this node itself");
    }
    if !state.swarm.suspend(id) {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    }
    node_response(&state, id)
}

/// Clear an operator disconnect, adopt a verified address change, and probe again.
async fn reconnect_node(State(state): State<GatewayState>, Path(node_id): Path<String>) -> Response {
    let Some(id) = known_peer(&state, &node_id) else {
        return unknown_peer(&node_id);
    };
    if id == state.swarm.identity() {
        return api_error(StatusCode::BAD_REQUEST, "cannot reconnect this node itself");
    }
    if !state.swarm.prepare_reconnect(id) {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    }
    adopt_pending(&state, id).await;
    probe_now(&state, id).await;
    node_response(&state, id)
}

fn known_peer(state: &GatewayState, node_id: &str) -> Option<NodeId> {
    let id = NodeId::try_from(node_id).ok()?;
    state.swarm.node_info(&id).map(|_| id)
}

fn unknown_peer(node_id: &str) -> Response {
    match NodeId::try_from(node_id) {
        Ok(id) => api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}")),
        Err(_) => api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters"),
    }
}

fn node_response(state: &GatewayState, id: NodeId) -> Response {
    match state.swarm.node_info(&id) {
        Some(node) => axum::Json(node_json(&state.swarm, &node)).into_response(),
        None => api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}")),
    }
}

async fn probe_now(state: &GatewayState, id: NodeId) {
    if let Some(peer) = state.swarm.node_info(&id) {
        crate::control::heartbeat_monitor::probe_peer(state.swarm.as_ref(), state.node_client.as_ref(), &peer).await;
    }
}

async fn adopt_pending(state: &GatewayState, id: NodeId) {
    let Some(node) = state.swarm.node_info(&id) else {
        return;
    };
    let Some((address, port, _)) = node.pending_address else {
        return;
    };
    let target = SocketAddr::new(address, port);
    match state.node_client.identity_beacon(target).await {
        Ok(beacon) if beacon.verify() && beacon.node_id == id.to_hex() => {
            state.swarm.accept_pending_address(id);
        }
        Ok(_) => state.swarm.set_last_error(id, "pending address did not present this node's signed identity"),
        Err(error) => state.swarm.set_last_error(id, &format!("pending address is not reachable: {error}")),
    }
}

/// Remove a known peer from the node table. Its beacons may re-discover it,
/// but its trust state and address are dropped. Needs the admin key.
async fn remove_node(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
) -> Response {
    let Ok(id) = NodeId::try_from(node_id.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters");
    };
    if id == state.swarm.identity() {
        return api_error(StatusCode::BAD_REQUEST, "cannot remove this node itself");
    }
    if state.swarm.node_info(&id).is_none() {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    }
    // Drop the node from memory and clear its persisted trust/address.
    let removed = state.swarm.remove_node(id);
    if !removed {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    }
    axum::Json(serde_json::json!({ "node_id": id.to_hex(), "removed": true }))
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

async fn embeddings(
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
pub(crate) async fn ensure_loaded(state: &GatewayState, target: &RouteTarget, model: &str) -> Result<(), Response> {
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

// ---------------------------------------------------------------------------
// Signed node-to-node API (served by every node)
// ---------------------------------------------------------------------------

/// Verify a node's signed request and return the caller and its body. Trust is
/// decided here too: only nodes this node's operator approved may drive its
/// LM Studio instance.
#[allow(clippy::result_large_err)]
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

#[allow(clippy::result_large_err)]
fn json_body(bytes: &[u8]) -> Result<serde_json::Value, Response> {
    serde_json::from_slice(bytes)
        .map_err(|_| api_error(StatusCode::BAD_REQUEST, "body must be JSON"))
}

#[allow(clippy::result_large_err)]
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

async fn node_trust_handler(State(state): State<GatewayState>, req: Request) -> Response {
    let (caller, _) = match authenticated_node_body(&state, req).await {
        Ok(ok) => ok,
        Err(response) => return response,
    };
    axum::Json(serde_json::json!({
        "trusts_caller": state.swarm.is_trusted_node(&caller),
    }))
    .into_response()
}

async fn node_status_handler(State(state): State<GatewayState>, req: Request) -> Response {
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
    fn thermal_body_copies_readings_and_leaves_gaps_null() {
        let empty = thermal_body(None);
        assert!(empty["cpu_temperature_c"].is_null());
        assert!(empty["cpu_fan_rpm"].is_null());
        assert_eq!(empty["gpus"].as_array().unwrap().len(), 0);
        let mut hw = crate::hardware::traits::HardwareSnapshot {
            cpu_temperature_c: Some(45.75),
            cpu_fan_rpm: None,
            ..Default::default()
        };
        hw.gpus.push(crate::hardware::traits::GpuInfo {
            index: 1,
            temperature_c: Some(28.0),
            fan_speed_percent: Some(30.0),
            ..Default::default()
        });
        let body = thermal_body(Some(&hw));
        assert_eq!(body["cpu_temperature_c"], 45.75);
        assert!(body["cpu_fan_rpm"].is_null());
        assert_eq!(body["gpus"][0]["index"], 1);
        assert_eq!(body["gpus"][0]["temperature_c"], 28.0);
        assert_eq!(body["gpus"][0]["fan_speed_percent"], 30.0);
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

    #[test]
    fn telemetry_auth_is_a_json_message_not_a_query_string() {
        assert_eq!(parse_telemetry_auth(r#"{"api_key":"secret"}"#).as_deref(), Some("secret"));
        assert!(parse_telemetry_auth("api_key=secret").is_none());
        assert!(parse_telemetry_auth(r#"{"api_key":""}"#).is_none());
        assert!(parse_telemetry_auth("{}").is_none());
    }

    #[tokio::test]
    async fn probe_count_stops_without_keeping_the_body() {
        let body = Body::from(vec![1u8, 2, 3, 4]);
        assert_eq!(super::count_discarded(body, 4).await.unwrap(), 4);
        let body = Body::from(vec![1u8, 2, 3, 4, 5]);
        assert!(super::count_discarded(body, 4).await.is_err());
    }

    #[test]
    fn ide_access_policy_restricts_non_loopback_by_default() {
        let lo4: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let lo6: std::net::IpAddr = "::1".parse().unwrap();
        let lan: std::net::IpAddr = "10.0.0.5".parse().unwrap();
        let ts: std::net::IpAddr = "100.64.0.20".parse().unwrap();

        assert!(check_ide_access(false, Some(lo4), None, None).is_ok());
        assert!(check_ide_access(false, Some(lo6), Some("http://[::1]:5173"), None).is_ok());
        assert!(check_ide_access(false, Some(lo4), Some("http://localhost:5173"), None).is_ok());
        assert!(check_ide_access(false, None, None, None).is_err());
        assert!(check_ide_access(false, Some(lan), None, None).is_err());
        assert!(check_ide_access(false, Some(ts), None, None).is_err());
        assert!(check_ide_access(false, Some(lo4), Some("http://192.168.1.5:5173"), None).is_err());
        assert!(check_ide_access(false, Some(lo4), Some("https://evil.example"), None).is_err());

        // Remote IDE opt-in allows private/Tailscale peers & local origins while blocking public origins.
        assert!(check_ide_access(true, Some(ts), Some("http://100.64.0.20:5173"), None).is_ok());
        assert!(check_ide_access(true, Some(lan), Some("https://evil.example"), None).is_err());
    }
}

async fn list_tools(State(state): State<GatewayState>) -> impl IntoResponse {
    axum::Json(serde_json::json!({"tools": state.tools.list()}))
}

async fn register_tool(
    State(state): State<GatewayState>,
    axum::Json(tool): axum::Json<crate::tools::registry::Tool>,
) -> Response {
    match state.tools.register(tool) {
        Ok(()) => (StatusCode::CREATED, "registered").into_response(),
        Err(e) => api_error(StatusCode::CONFLICT, e),
    }
}


async fn execute_tool(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    axum::Json(args): axum::Json<serde_json::Value>,
) -> Response {
    if id == "qr" {
        let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
        let size = args.get("size").and_then(|v| v.as_u64()).unwrap_or(256) as u32;
        return match crate::tools::qr::generate_png(text, size, qrcode::EcLevel::M) {
            Ok(png) => {
                use base64::Engine;
                let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
                axum::Json(serde_json::json!({"ok": true, "png_base64": b64})).into_response()
            }
            Err(e) => api_error(StatusCode::BAD_REQUEST, e),
        };
    }
    match state.tools.execute_named(&id, args).await {
        Ok(result) => axum::Json(serde_json::json!({"ok": result.ok, "output": result.output})).into_response(),
        Err(error) => api_error(StatusCode::NOT_FOUND, error),
    }
}
