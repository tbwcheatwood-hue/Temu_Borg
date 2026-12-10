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

use crate::auth::NonceCache;
use crate::control::SwarmControl;
use crate::control::swarm_broker::NodeClient;
use crate::data::limit::RateLimiter;
use crate::data::streaming::ProxyClient;
use crate::discovery::Beacon;
use crate::hardware::traits::HardwareAdapter;
use crate::ide::{checkpoint, fs, tail, terminal};
use crate::identity::GatewayAuth;
use crate::llama::{LlamaBins, LlamaPlan, RpcPeer, child_reusable, model_path_allowed, plan};
use crate::lms::LmsAdapter;
use crate::telemetry::TelemetryHub;
use axum::Router as AxumRouter;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::StreamExt;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;

pub mod assimilate;
pub mod conversations;
pub mod mcp_tasks;
pub mod memory;
pub mod traces;
pub mod inference;
pub mod node_api;
pub mod nodes;
pub mod upstreams;
#[path = "../orch_http.rs"]
mod orch_http;

pub use inference::ensure_loaded;

/// Error shape used for every API under `/api` except `/v1`.
/// Streamable-HTTP MCP lockdown: read `Mcp-Method` / `Mcp-Name` from the
/// transport headers and refuse a blocked tier before the JSON-RPC body is
/// deserialized. A request without those headers falls through to the body
/// check inside `SwarmToolRouter`.
async fn enforce_mcp_headers(
    State(state): State<GatewayState>,
    request: Request,
    next: Next,
) -> Response {
    if let Some(rejection) = crate::mcp::locked_by_headers(state.mcp_router.lockdown(), request.headers()) {
        return (
            StatusCode::LOCKED,
            axum::Json(serde_json::json!({
                "ok": false,
                "status": rejection.status,
                "exit_code": rejection.exit_code,
                "output": rejection.message,
            })),
        )
            .into_response();
    }
    next.run(request).await
}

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
pub fn api_error_with_category(
    status: StatusCode,
    category: &str,
    message: impl Into<String>,
) -> Response {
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
pub(super) fn openai_error(
    status: StatusCode,
    message: impl Into<String>,
) -> (StatusCode, axum::Json<serde_json::Value>) {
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
    pub mcp_router: Arc<crate::mcp::distributed::SwarmToolRouter>,
    pub pipelines: Arc<crate::pipeline::PipelineExecutor>,
    pub limiter: Arc<RateLimiter>,
    pub probe_limiter: Arc<RateLimiter>,
    pub beacon: Arc<dyn Fn() -> Option<Beacon> + Send + Sync>,
    pub llama: Arc<LlamaRuntime>,
    pub orchestrator: Arc<crate::orchestrator::Orchestrator>,
    pub ide_workspace: crate::ide::fs::IdeWorkspace,
    pub ide_snapshots: Arc<crate::ide::patch::IdeSnapshotStore>,
    pub ide_allow_remote: bool,
    pub terminals: Arc<crate::ide::terminal::TerminalSessionRegistry>,
    pub tool_approvals: Arc<crate::tools::approval::ToolApprovalGate>,
    pub compacting_conversations: Arc<Mutex<HashSet<String>>>,
    /// Tailscale `whois` cache for incoming tailnet peers.
    pub whois: Arc<crate::identity_whois::WhoisCache>,
    /// Bounded per-node telemetry ring buffers used by fault triage.
    pub triage: Arc<crate::control::triage::TriageRegistry>,
    /// Cross-session prefix-hash KV cache, used as a router boost.
    pub prefix_cache: Arc<crate::data::prefix_cache::PrefixCache>,
    /// Live EWMA TTFT/TPOT per `(node, model)`.
    pub latency: Arc<crate::data::prefix_cache::LatencyTracker>,
    /// W3C trace span store.
    pub traces: Arc<crate::trace::TraceStore>,
    /// Cached MCP `tools/list` catalogs that honor `ttlMs`.
    pub catalog: Arc<crate::mcp::catalog::CatalogCache>,
    /// Daemon-managed async MCP tasks.
    pub mcp_tasks: Arc<crate::mcp::tasks::TaskRegistry>,
    /// On-demand `llama.cpp` RPC assimilation cluster.
    pub assimilate: Arc<crate::control::assimilate::AssimilateManager>,
    /// Workspace memories in SQLite plus the `.temu-borg/memory.md` ledger sync.
    pub repo_memory: Arc<crate::repo_memory::hub::RepoMemoryHub>,
}

/// Resolved caller identity, stamped onto the request by middleware.
#[derive(Clone, Debug)]
pub struct CallerWhois(pub crate::identity_whois::WhoisResolution);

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
        let mut cmd =
            crate::llama::command(argv).ok_or_else(|| "empty llama-server command".to_string())?;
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
        .route("/v1/models", get(inference::list_models))
        .route("/v1/chat/completions", post(inference::chat_completions))
        .route("/v1/agent/completions", post(crate::data::agent::handle))
        .route(
            "/v1/workspace/{name}",
            get(crate::data::agent::workspace_png),
        )
        .route("/v1/ollama/models", get(crate::data::agent::ollama_models))
        .route("/v1/embeddings", post(inference::embeddings))
        .route("/orchestrator/status", get(orch_http::status))
        .route("/orchestrator/agents", get(orch_http::agents))
        .route("/orchestrator/workflows", get(orch_http::list_workflows))
        .route("/orchestrator/tasks", post(orch_http::submit_task))
        .route("/orchestrator/tasks/{id}", get(orch_http::get_task))
        .route(
            "/orchestrator/tasks/{id}/cancel",
            post(orch_http::cancel_task),
        )
        .route("/orchestrator/consensus/{id}", get(orch_http::consensus))
        .route(
            "/orchestrator/circuit-breakers",
            get(orch_http::circuit_breakers),
        )
        .route("/orchestrator/gpus", get(orch_http::gpus))
        .route("/orchestrator/metrics", get(orch_http::metrics))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            rate_limit,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_api_key,
        ));
    let admin: AxumRouter<GatewayState> = AxumRouter::new()
        .route("/api/node/role", get(nodes::get_node_role))
        .route("/api/nodes", get(nodes::list_nodes))
        .route("/api/nodes/add", post(nodes::add_node))
        .route(
            "/api/nodes/discover-tailscale",
            post(nodes::discover_tailscale_peers),
        )
        .route(
            "/api/nodes/test-fanout",
            post(nodes::test_multi_node_fanout),
        )
        .route(
            "/api/nodes/{node_id}",
            get(nodes::get_node).delete(nodes::remove_node),
        )
        .route(
            "/api/nodes/{node_id}/role",
            post(nodes::set_node_role_proxy),
        )
        .route(
            "/api/nodes/{node_id}/handoff",
            post(nodes::handoff_node),
        )
        .route("/api/nodes/{node_id}/trust", post(nodes::set_node_trust))
        .route("/api/nodes/{node_id}/connect", post(nodes::connect_node))
        .route(
            "/api/nodes/{node_id}/disconnect",
            post(nodes::disconnect_node),
        )
        .route(
            "/api/nodes/{node_id}/reconnect",
            post(nodes::reconnect_node),
        )
        .route(
            "/api/nodes/{node_id}/endpoints",
            post(nodes::add_node_endpoint),
        )
        .route(
            "/api/nodes/{node_id}/workloads",
            post(nodes::set_node_workloads),
        )
        .route("/api/nodes/{node_id}/drain", post(nodes::drain_node))
        .route(
            "/api/nodes/{node_id}/settings",
            post(nodes::update_node_settings),
        )
        .route(
            "/api/nodes/{node_id}/test-inference",
            post(nodes::test_node_inference),
        )
        .route(
            "/api/nodes/{node_id}/ide/fs/{*rest}",
            get(fs::proxy_node_fs)
                .post(fs::proxy_node_fs)
                .put(fs::proxy_node_fs)
                .delete(fs::proxy_node_fs),
        )
        .route("/api/network/diagnostics", get(nodes::network_diagnostics))
        .route("/api/roles", post(nodes::set_role))
        .route(
            "/api/roles/{role}",
            axum::routing::delete(nodes::delete_role),
        )
        .route(
            "/api/scheduling",
            get(nodes::get_scheduling).post(nodes::set_scheduling),
        )
        .route(
            "/api/tools",
            get(nodes::list_tools).post(nodes::register_tool),
        )
        .route("/api/tools/{id}/execute", post(nodes::execute_tool))
        .route(
            "/api/tools/capabilities",
            get(crate::data::agent::list_capabilities).post(crate::data::agent::set_capability),
        )
        .route("/api/mcp/registry", get(nodes::mcp_registry))
        .route("/api/mcp/dispatch", post(nodes::mcp_dispatch))
        .route(
            "/api/mcp/lockdown",
            get(nodes::get_mcp_lockdown).post(nodes::set_mcp_lockdown),
        )
        .route("/api/nodes/{node_id}/triage", post(nodes::triage_node))
        .route("/api/diagnose", post(nodes::diagnose_node))
        .route(
            "/api/memories",
            get(memory::list_memories).post(memory::create_memory),
        )
        .route("/api/memories/sync", post(memory::run_sync))
        .route("/api/memories/sync/status", get(memory::sync_status))
        .route(
            "/api/memories/sync/config",
            axum::routing::patch(memory::set_sync_config),
        )
        .route(
            "/api/memories/{id}",
            axum::routing::patch(memory::update_memory).delete(memory::delete_memory),
        )
        .route("/api/traces", get(traces::list_traces))
        .route("/api/traces/slow", get(traces::slow_traces))
        .route("/api/traces/{trace_id}", get(traces::get_trace))
        .route(
            "/api/mcp/tasks",
            get(mcp_tasks::list_tasks).post(mcp_tasks::create_task),
        )
        .route(
            "/api/mcp/tasks/{task_id}",
            get(mcp_tasks::get_task).delete(mcp_tasks::cancel_task),
        )
        .route("/api/mcp/tasks/{task_id}/stream", get(mcp_tasks::task_stream))
        .route("/api/mcp/cache/invalidate", post(mcp_tasks::invalidate_catalog))
        .route("/api/mcp/upstreams", get(upstreams::list_upstreams))
        .route(
            "/api/mcp/upstreams/{name}/refresh",
            post(upstreams::refresh_upstream),
        )
        .route("/api/swarm/assimilate", post(assimilate::start_assimilate))
        .route(
            "/api/swarm/assimilate/status",
            get(assimilate::assimilate_status),
        )
        .route(
            "/api/swarm/assimilate/release",
            post(assimilate::release_assimilate),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            enforce_mcp_headers,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_admin_key,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_allowed_origin,
        ));
    let pipelines_router: AxumRouter<GatewayState> = AxumRouter::new()
        .route(
            "/api/mcp/approvals/{approval_id}",
            post(nodes::resolve_mcp_approval),
        )
        .route(
            "/api/agent/approvals/{approval_id}",
            post(crate::data::agent::resolve_approval),
        )
        .route(
            "/api/conversations",
            get(conversations::list_conversations)
                .post(conversations::create_conversation)
                .delete(conversations::clear_conversations),
        )
        .route(
            "/api/conversations/{id}",
            get(conversations::get_conversation)
                .put(conversations::put_conversation)
                .delete(conversations::delete_conversation),
        )
        .route(
            "/api/conversations/{id}/compact",
            post(conversations::compact_conversation),
        )
        .route("/api/context/budget", get(conversations::context_budget))
        .route("/api/pipelines/presets", get(nodes::pipeline_presets))
        .route("/api/pipelines/preflight", post(nodes::pipeline_preflight))
        .route("/api/pipelines/run", post(nodes::pipeline_run))
        .route("/api/pipelines/{id}", get(nodes::pipeline_get))
        .route("/api/pipelines/{id}/events", get(nodes::pipeline_events))
        .route("/api/swarm/tail", get(tail::tail_sse))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_any_key,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_allowed_origin,
        ));
    // IDE surface: restricted to loopback (127.0.0.1 / ::1) unless
    // `ide.allow_remote = true`. The file explorer and terminal REST APIs
    // require the admin key; the terminal WebSocket authenticates on the
    // first frame (admin key) or Bearer header.
    let ide_fs = fs::router().layer(axum::middleware::from_fn_with_state(
        state.clone(),
        require_admin_key,
    ));
    let ide_ckpt = checkpoint::router().layer(axum::middleware::from_fn_with_state(
        state.clone(),
        require_admin_key,
    ));
    let ide_term_rest = terminal::rest_router().layer(axum::middleware::from_fn_with_state(
        state.clone(),
        require_admin_key,
    ));
    let ide = AxumRouter::new()
        .nest("/api/fs", ide_fs)
        .merge(ide_ckpt)
        .merge(ide_term_rest)
        .merge(terminal::ws_router())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_ide_loopback,
        ));
    // `/api/node/identity` and `/api/node/probe` are unauthenticated, like a beacon.
    // The other `/api/node/*` routes authenticate by signature inside each handler.
    let node_api: AxumRouter<GatewayState> = AxumRouter::new()
        .route("/api/node/identity", get(node_identity))
        .route("/api/node/probe", post(probe_sink))
        .route("/api/node/status", get(node_api::node_status_handler))
        .route("/api/node/trust", get(node_api::node_trust_handler))
        .route("/api/node/models", get(node_api::node_models_handler))
        .route("/api/node/models/load", post(node_api::node_load_handler))
        .route(
            "/api/node/models/unload",
            post(node_api::node_unload_handler),
        )
        .route(
            "/api/node/ide/fs/{*rest}",
            get(fs::node_ide_fs)
                .post(fs::node_ide_fs)
                .put(fs::node_ide_fs)
                .delete(fs::node_ide_fs),
        );
    let worker_api: AxumRouter<GatewayState> = AxumRouter::new()
        .route("/api/node/drain", post(nodes::drain_self))
        .route("/api/node/role", post(nodes::post_node_role))
        .route("/api/mcp/tools", get(nodes::list_local_mcp_tools))
        .route("/api/mcp/execute", post(nodes::execute_local_mcp_tool))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            enforce_mcp_headers,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_worker_or_key,
        ));
    with_ui(
        AxumRouter::new()
            .route("/health", get(health))
            .route("/telemetry", get(telemetry_ws))
            .route("/api/swarm/tail/ws", get(tail::tail_ws)),
    )
    .merge(v1)
        .merge(admin)
        .merge(pipelines_router)
        .merge(node_api)
        .merge(worker_api)
        .merge(ide)
        .layer(DefaultBodyLimit::max(state.max_body_bytes))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            stamp_caller_identity,
        ))
        .layer(axum::middleware::from_fn(cors_middleware))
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

/// Resolve the Tailscale identity of a CGNAT peer once per TTL, then attach it
/// to the request. LAN peers are never looked up, so nothing changes for them.
async fn stamp_caller_identity(
    State(state): State<GatewayState>,
    mut req: Request,
    next: Next,
) -> Response {
    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    if let Some(ip) = peer_ip.filter(|ip| crate::identity_whois::is_tailnet(*ip)) {
        let resolution = state.whois.resolve(ip).await;
        req.extensions_mut().insert(CallerWhois(resolution));
    }
    next.run(req).await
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

/// Marker request extension inserted after Ed25519 signature + trust verification passes.
#[derive(Clone, Copy, Debug)]
pub struct VerifiedPeerNode(pub crate::identity::NodeId);

/// Verify either Bearer key or Ed25519 signed node request headers from a trusted peer.
async fn verify_signed_node_request(
    state: &GatewayState,
    req: Request,
) -> Result<Request, Box<Response>> {
    let (mut parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, state.max_body_bytes)
        .await
        .map_err(|_| {
            Box::new(api_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body too large or unreadable",
            ))
        })?;
    let auth = crate::auth::NodeRequestAuth::parse(&parts.headers)
        .map_err(|e| Box::new(api_error(StatusCode::UNAUTHORIZED, e.to_string())))?;
    auth.verify(
        parts.method.as_str(),
        parts.uri.path(),
        &bytes,
        &state.nonces,
    )
    .map_err(|e| Box::new(api_error(StatusCode::UNAUTHORIZED, e.to_string())))?;
    if !state.swarm.is_trusted_node(&auth.node_id) {
        return Err(Box::new(api_error(
            StatusCode::FORBIDDEN,
            format!("node {} is not trusted by this node", auth.node_id),
        )));
    }
    parts.extensions.insert(VerifiedPeerNode(auth.node_id));
    Ok(Request::from_parts(parts, Body::from(bytes)))
}

/// Bearer check for `/v1`, also accepting Ed25519-signed requests from trusted swarm peers
/// when proxying `/v1/chat/completions` over `:8080`.
async fn require_api_key(State(state): State<GatewayState>, req: Request, next: Next) -> Response {
    if req.headers().contains_key(crate::auth::HDR_NODE_ID) {
        return match verify_signed_node_request(&state, req).await {
            Ok(verified_req) => next.run(verified_req).await,
            Err(resp) => *resp,
        };
    }
    if state.auth.check_api_key(bearer(&req)) {
        return next.run(req).await;
    }
    openai_error(StatusCode::UNAUTHORIZED, "invalid or missing API key").into_response()
}

/// Admin-key check for the operator API.
async fn require_admin_key(
    State(state): State<GatewayState>,
    req: Request,
    next: Next,
) -> Response {
    if state.auth.check_admin_key(bearer(&req)) {
        return next.run(req).await;
    }
    api_error(StatusCode::UNAUTHORIZED, "invalid or missing admin API key")
}

/// Accepts either gateway or admin key (used by UI-facing pipeline endpoints).
async fn require_any_key(State(state): State<GatewayState>, req: Request, next: Next) -> Response {
    let token = bearer(&req);
    if state.auth.check_api_key(token) || state.auth.check_admin_key(token) {
        return next.run(req).await;
    }
    api_error(StatusCode::UNAUTHORIZED, "invalid or missing API key")
}

/// Accepts Ed25519-signed trusted-peer requests OR Bearer gateway/admin keys.
async fn require_worker_or_key(
    State(state): State<GatewayState>,
    req: Request,
    next: Next,
) -> Response {
    if req.headers().contains_key(crate::auth::HDR_NODE_ID) {
        return match verify_signed_node_request(&state, req).await {
            Ok(verified_req) => next.run(verified_req).await,
            Err(resp) => *resp,
        };
    }
    let token = bearer(&req);
    if state.auth.check_admin_key(token) || state.auth.check_api_key(token) {
        return next.run(req).await;
    }
    api_error(StatusCode::UNAUTHORIZED, "invalid or missing credentials")
}

/// CORS & SSE streaming middleware for cross-node Tailscale browser/UI traffic.
async fn cors_middleware(req: Request, next: Next) -> Response {
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let allowed_origin = match origin.as_deref() {
        Some(o) if crate::data::orchestrate::origin_allowed(Some(o), host.as_deref()) => {
            Some(o.to_string())
        }
        Some(_) => None,
        None => Some("*".to_string()),
    };

    if req.method() == axum::http::Method::OPTIONS {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        apply_cors_headers(resp.headers_mut(), allowed_origin.as_deref());
        return resp;
    }

    let mut resp = next.run(req).await;
    apply_cors_headers(resp.headers_mut(), allowed_origin.as_deref());
    resp
}

fn apply_cors_headers(headers: &mut axum::http::HeaderMap, origin: Option<&str>) {
    if let Some(o) = origin
        && let Ok(val) = header::HeaderValue::from_str(o)
    {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
    }
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        header::HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        header::HeaderValue::from_static(
            "Authorization, Content-Type, X-Affinity-Key, X-Session-Id, X-Pipeline-Stage-Key, X-Swarm-Local-Only, X-Lms-Node-Id, X-Lms-Node-Key, X-Lms-Timestamp, X-Lms-Nonce, X-Lms-Signature",
        ),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        header::HeaderValue::from_static(
            "X-Swarm-Node-Id, X-Swarm-Node-Name, X-Swarm-Affinity-Hit, X-Swarm-Failover",
        ),
    );
    headers.insert(header::VARY, header::HeaderValue::from_static("Origin"));
}

/// Reject browser cross-origin admin requests from public/non-local origins.
async fn require_allowed_origin(req: Request, next: Next) -> Response {
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok());
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok());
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
            return Err(
                "IDE endpoints are restricted to loopback (127.0.0.1 / ::1); set ide.allow_remote = true or LM_SWARM_IDE_ALLOW_REMOTE=true to enable remote access",
            );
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
async fn require_ide_loopback(
    State(state): State<GatewayState>,
    req: Request,
    next: Next,
) -> Response {
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok());
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok());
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
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    if !crate::data::orchestrate::origin_allowed(origin, host) {
        return openai_error(StatusCode::FORBIDDEN, "websocket origin is not local")
            .into_response();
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
    let workspace = state.ide_workspace.clone();
    ws.on_upgrade(move |socket| {
        telemetry_socket(
            socket,
            state.telemetry.clone(),
            state.swarm.clone(),
            auth,
            workspace,
        )
    })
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
    workspace: crate::ide::fs::IdeWorkspace,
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
        swarm
            .node_info(&swarm.identity())
            .and_then(|n| n.hardware)
            .map(|hw| crate::telemetry::hardware_sample(swarm.identity(), hw, None))
    }) {
        let text = serde_json::to_string(&sample).unwrap_or_default();
        if socket.send(Message::Text(text.into())).await.is_err() {
            return;
        }
    }
    let mut samples = hub.subscribe();
    let mut fs_events = workspace.subscribe();
    loop {
        tokio::select! {
            sample = samples.recv() => {
                let sample = match sample {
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
            event = fs_events.recv() => {
                let text = match event {
                    Ok(text) => text,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                if socket.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
        }
    }
}

fn resolve_advertised_endpoint(state: &GatewayState) -> Option<String> {
    let bind_addr = state.swarm.config().gateway.bind_addr;
    let port = bind_addr.port();
    if port == 0 {
        return None;
    }
    let reachable = crate::discovery::local_reachable_addresses();
    if let Some(ts_ip) = reachable
        .tailscale_ips
        .first()
        .and_then(|s| s.parse::<std::net::IpAddr>().ok())
    {
        return Some(crate::discovery::format_http_origin(ts_ip, port));
    }
    if !bind_addr.ip().is_unspecified() && !bind_addr.ip().is_loopback() {
        return Some(crate::discovery::format_http_origin(bind_addr.ip(), port));
    }
    if let Some(lan_ip) = reachable
        .lan_ips
        .first()
        .and_then(|s| s.parse::<std::net::IpAddr>().ok())
    {
        return Some(crate::discovery::format_http_origin(lan_ip, port));
    }
    if !bind_addr.ip().is_unspecified() {
        return Some(crate::discovery::format_http_origin(bind_addr.ip(), port));
    }
    None
}

async fn node_identity(State(state): State<GatewayState>) -> Response {
    let Some(beacon) = (state.beacon)() else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "node identity is not available",
        );
    };
    let mut val = serde_json::to_value(&beacon).unwrap_or_else(|_| serde_json::json!({}));
    let identity = state.swarm.identity();
    let info = state.swarm.node_info(&identity);
    let (total_mb, used_mb, free_mb) = info.as_ref().map(|n| n.vram_mb()).unwrap_or((0, 0, 0));
    let (loaded_models, models_json, tool_calling_count) = {
        let reg_arc = state.swarm.registry();
        let reg = reg_arc.read().unwrap();
        let loaded = reg.loaded_models_on(&identity);
        let all_on_node = reg.models_on_node(&identity);
        let mut tc_count = 0usize;
        let models_json: Vec<serde_json::Value> = all_on_node
            .iter()
            .map(|m| {
                if m.capabilities.tool_calling == Some(true) {
                    tc_count += 1;
                }
                serde_json::json!({
                    "id": m.id,
                    "loaded": m.load_state == crate::registry::LoadState::Loaded,
                    "tool_calling": m.capabilities.tool_calling,
                    "context_window": m.context_window,
                    "memory_requirement_bytes": m.memory_requirement_bytes,
                    "quantization": m.quantization.to_string(),
                })
            })
            .collect();
        (loaded, models_json, tc_count)
    };
    let backend_online = matches!(
        tokio::time::timeout(Duration::from_millis(800), state.lms.server_running()).await,
        Ok(Ok(true))
    );
    let backend_status = if backend_online {
        "online"
    } else {
        "unavailable"
    };
    let mcp_tools = state.mcp_router.local_tools();
    let tailscale_ipv4 = info.as_ref().and_then(|n| n.tailscale_ip.clone());
    let tailscale_ipv6 = crate::discovery::tailscale::detect_local_tailscale_ipv6();
    let advertised_endpoint = resolve_advertised_endpoint(&state);
    let gpus: Vec<serde_json::Value> = info
        .as_ref()
        .and_then(|n| n.hardware.as_ref())
        .map(|hw| {
            hw.gpus
                .iter()
                .map(|g| {
                    let vram_avail = match (g.vram_total_bytes, g.vram_used_bytes) {
                        (Some(t), Some(u)) => Some(t.saturating_sub(u)),
                        _ => None,
                    };
                    serde_json::json!({
                        "index": g.index,
                        "name": g.name,
                        "vendor": g.vendor.to_string(),
                        "utilization_percent": g.utilization_percent,
                        "vram_total_bytes": g.vram_total_bytes,
                        "vram_used_bytes": g.vram_used_bytes,
                        "vram_available_bytes": vram_avail,
                        "temperature_c": g.temperature_c,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    if let Some(obj) = val.as_object_mut() {
        obj.insert(
            "hostname".into(),
            serde_json::json!(
                info.as_ref()
                    .map(|n| n.hostname.clone())
                    .unwrap_or_default()
            ),
        );
        obj.insert("os".into(), serde_json::json!(std::env::consts::OS));
        obj.insert("arch".into(), serde_json::json!(std::env::consts::ARCH));
        obj.insert(
            "daemon_version".into(),
            serde_json::json!(env!("CARGO_PKG_VERSION")),
        );
        obj.insert(
            "advertised_endpoint".into(),
            serde_json::json!(advertised_endpoint),
        );
        obj.insert("tailscale_ip".into(), serde_json::json!(tailscale_ipv4));
        obj.insert("tailscale_ipv4".into(), serde_json::json!(tailscale_ipv4));
        obj.insert("tailscale_ipv6".into(), serde_json::json!(tailscale_ipv6));
        obj.insert("gpus".into(), serde_json::json!(gpus));
        obj.insert(
            "vram".into(),
            serde_json::json!({
                "total_mb": total_mb,
                "used_mb": used_mb,
                "free_mb": free_mb,
                "available_mb": free_mb,
                "telemetry_available": total_mb > 0,
            }),
        );
        obj.insert(
            "state".into(),
            serde_json::json!(
                info.as_ref()
                    .map(|n| n.operational_state())
                    .unwrap_or("online")
            ),
        );
        obj.insert(
            "inference_backend".into(),
            serde_json::json!({
                "status": backend_status,
                "url": state.swarm.config().node.effective_inference_base(),
                "loaded_models": loaded_models,
            }),
        );
        obj.insert("loaded_models".into(), serde_json::json!(loaded_models));
        obj.insert("model_details".into(), serde_json::json!(models_json));
        obj.insert(
            "model_capabilities".into(),
            serde_json::json!({
                "total_models": models_json.len(),
                "loaded_models": loaded_models.len(),
                "tool_calling_models": tool_calling_count,
            }),
        );
        obj.insert("mcp_tools".into(), serde_json::json!(mcp_tools));
        obj.insert(
            "role_tags".into(),
            serde_json::json!(info.as_ref().map(|n| n.roles.clone()).unwrap_or_default()),
        );
        obj.insert(
            "pinned_models".into(),
            serde_json::json!(
                info.as_ref()
                    .map(|n| n.pinned_models.clone())
                    .unwrap_or_default()
            ),
        );
        obj.insert(
            "lock_loaded_model".into(),
            serde_json::json!(info.as_ref().is_some_and(|n| n.lock_loaded_model)),
        );
    }
    axum::Json(val).into_response()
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

async fn root_redirect() -> axum::response::Redirect {
    axum::response::Redirect::to("/health")
}

/// Add the built console when it exists. The API keeps its own routes; only
/// `/` and `/assets/*` are handled here, so an unknown API path never returns
/// HTML by accident.
fn with_ui(app: AxumRouter<GatewayState>) -> AxumRouter<GatewayState> {
    let Some(dir) = find_ui_dir(ui_dir_candidates()) else {
        return app.route("/", get(root_redirect));
    };
    app.route_service("/", ServeFile::new(dir.join("index.html")))
        .nest_service("/assets", ServeDir::new(dir.join("assets")))
}

fn ui_dir_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(dir) = std::env::var("LM_SWARM_UI_DIR")
        && !dir.trim().is_empty()
    {
        out.push(PathBuf::from(dir));
    }
    out.push(PathBuf::from("frontend/dist"));
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin_dir) = exe.parent()
    {
        out.push(bin_dir.join("frontend/dist"));
        if let Some(prefix) = bin_dir.parent() {
            out.push(prefix.join("share/lm-swarm/frontend"));
            out.push(prefix.join("frontend/dist"));
        }
    }
    if let Some(data) = dirs_next::data_dir() {
        out.push(data.join("lm-swarm/frontend"));
    }
    out.push(PathBuf::from("/usr/local/share/lm-swarm/frontend"));
    out.push(PathBuf::from("/usr/share/lm-swarm/frontend"));
    out
}

fn find_ui_dir(candidates: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    candidates
        .into_iter()
        .find(|dir| dir.join("index.html").is_file() && dir.join("assets").is_dir())
}

#[cfg(test)]
mod ui_tests {
    use super::*;

    #[test]
    fn ui_dir_requires_an_index_and_assets() {
        let dir = std::env::temp_dir().join(format!("lm-swarm-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(find_ui_dir([dir.clone()]).is_none());
        std::fs::write(dir.join("index.html"), "<div id=\"root\"></div>").unwrap();
        assert!(find_ui_dir([dir.clone()]).is_none());
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        assert_eq!(find_ui_dir([dir.clone()]), Some(dir.clone()));
        let _ = std::fs::remove_dir_all(dir);
    }
}

async fn health(State(state): State<GatewayState>) -> axum::Json<serde_json::Value> {
    let identity = state.swarm.identity();
    let info = state.swarm.node_info(&identity);
    let hardware = info.as_ref().and_then(|node| node.hardware.clone());
    let (total_mb, used_mb, free_mb) = info.as_ref().map(|n| n.vram_mb()).unwrap_or((0, 0, 0));
    let loaded_models = state
        .swarm
        .registry()
        .read()
        .unwrap()
        .loaded_models_on(&identity);
    let backend_online = matches!(
        tokio::time::timeout(Duration::from_millis(800), state.lms.server_running()).await,
        Ok(Ok(true))
    );
    let backend_status = if backend_online {
        "online"
    } else {
        "unavailable"
    };
    let mcp_tools = state.mcp_router.local_tools();
    axum::Json(serde_json::json!({
        "status": "ok",
        "service": "lm-swarm-gateway",
        "endpoint": "/v1",
        "node_id": identity.to_hex(),
        "hostname": info.as_ref().map(|n| n.hostname.clone()).unwrap_or_default(),
        "os": std::env::consts::OS,
        "tailscale_ip": info.as_ref().and_then(|n| n.tailscale_ip.clone()),
        "state": info.as_ref().map(|n| n.operational_state()).unwrap_or("online"),
        "vram": {
            "total_mb": total_mb,
            "used_mb": used_mb,
            "free_mb": free_mb,
        },
        "inference_backend": {
            "status": backend_status,
            "url": state.swarm.config().node.effective_inference_base(),
            "loaded_models": loaded_models,
        },
        "loaded_models": loaded_models,
        "mcp_tools": mcp_tools,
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

#[cfg(test)]
mod tests {
    use super::node_api::model_field;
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
        assert_eq!(
            model_field(&serde_json::json!({ "model": "m" })).unwrap(),
            "m"
        );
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
        assert_eq!(
            parse_telemetry_auth(r#"{"api_key":"secret"}"#).as_deref(),
            Some("secret")
        );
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

    #[tokio::test]
    async fn node_identity_endpoint_reports_runtime_fields_without_unspecified_endpoint() {
        use crate::control::{SchedulingEngine, VramBroker};
        use crate::hardware::traits::{GpuInfo, GpuVendor, HardwareSnapshot};
        use crate::identity::NodeIdentity;
        use crate::lms::MockLmsAdapter;
        use crate::registry::{LoadState, ModelEntry, ModelRegistry};
        use crate::store::Store;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("id.db")).unwrap());
        let ident = NodeIdentity::generate("id-node".into()).unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.gateway.bind_addr = "0.0.0.0:8080".parse().unwrap();
        cfg.tools.workspace = Some(dir.path().join("ws").display().to_string());
        cfg.tools.mcp.clear();
        let mut reg = ModelRegistry::new();
        let mut m = ModelEntry::new("qwen-local".into(), "qwen-local".into());
        m.host_node = Some(ident.id());
        m.load_state = LoadState::Loaded;
        m.capabilities.tool_calling = Some(true);
        reg.upsert(m);
        let reg = Arc::new(std::sync::RwLock::new(reg));
        let swarm = Arc::new(SwarmControl::new(
            cfg.clone(),
            ident.id(),
            Arc::new(SchedulingEngine::new()),
            Arc::new(VramBroker::new(cfg.vram.clone())),
            store.clone(),
            Arc::clone(&reg),
        ));
        swarm.register_self(
            "id-node".into(),
            std::env::consts::OS.into(),
            std::env::consts::ARCH.into(),
            8080,
        );
        swarm.update_hardware(
            ident.id(),
            HardwareSnapshot {
                gpus: vec![GpuInfo {
                    index: 0,
                    vendor: GpuVendor::Nvidia,
                    name: Some("RTX 4090".into()),
                    vram_total_bytes: Some(24 * 1024 * 1024 * 1024),
                    vram_used_bytes: Some(4 * 1024 * 1024 * 1024),
                    utilization_percent: Some(37.5),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let node_id = ident.id();
        let pub_key = ident.public_key_hex();
        let signing = ident.signing_key().unwrap();
        let beacon: Arc<dyn Fn() -> Option<Beacon> + Send + Sync> = Arc::new(move || {
            crate::discovery::build_own_beacon(
                node_id,
                pub_key.clone(),
                "id-node".into(),
                8080,
                vec!["qwen-local".into()],
                Some("nvidia".into()),
                Some(24 * 1024 * 1024 * 1024),
                Some(4 * 1024 * 1024 * 1024),
                0,
                1234,
                &signing,
            )
            .ok()
        });
        let router = Arc::new(crate::data::routing::Router::new(
            Arc::clone(&swarm),
            swarm.scheduler(),
        ));
        let proxy = Arc::new(ProxyClient::new(Duration::from_secs(5)));
        let node_client = Arc::new(NodeClient::new(
            ident.signing_key().unwrap(),
            ident.id(),
            ident.public_key_hex(),
            Duration::from_secs(5),
        ));
        let tools = Arc::new(crate::tools::ToolService::bootstrap(&cfg.tools, dir.path()).await);
        let mcp_router = Arc::new(crate::mcp::distributed::SwarmToolRouter::new(
            Arc::clone(&swarm),
            Arc::clone(&tools),
            Arc::clone(&node_client),
        ));
        let pipelines = Arc::new(crate::pipeline::PipelineExecutor::new(
            Arc::clone(&swarm),
            Arc::clone(&router),
            Arc::clone(&proxy),
            Arc::clone(&node_client),
            Arc::clone(&mcp_router),
        ));
        let prefix_cache = Arc::new(crate::data::prefix_cache::PrefixCache::new(
            16,
            Duration::from_secs(60),
        ));
        let latency = Arc::new(crate::data::prefix_cache::LatencyTracker::new(0.3));
        let trace_store = Arc::new(crate::trace::TraceStore::new(
            Arc::new(
                crate::store::Store::open(&dir.path().join("test-traces.db"))
                    .expect("opening test trace store"),
            ),
            &crate::config::TraceConfig::default(),
        ));
        let catalog = Arc::new(crate::mcp::catalog::CatalogCache::new(Duration::from_secs(
            60,
        )));
        let test_tasks = Arc::new(crate::mcp::tasks::TaskRegistry::new(
            8,
            Duration::from_secs(30),
        ));
        let assimilate = crate::control::assimilate::AssimilateManager::new(
            Arc::clone(&swarm),
            LlamaBins {
                server: None,
                rpc: None,
            },
            crate::config::AssimilateConfig::default(),
            crate::config::LlamaConfig::default(),
            mcp_router.tail_hub(),
        );
        let state = GatewayState {
            repo_memory: crate::repo_memory::hub::RepoMemoryHub::new(
                Arc::clone(&store),
                Arc::new(mcp_router.lockdown_handle()),
            ),
            prefix_cache,
            latency,
            traces: trace_store,
            catalog,
            mcp_tasks: test_tasks,
            assimilate,
            swarm,
            router,
            proxy,
            node_client,
            lms: Arc::new(MockLmsAdapter::default()),
            hardware: Arc::new(crate::hardware::CommonHardwareAdapter::new()),
            auth: Arc::new(GatewayAuth {
                enabled: false,
                api_key: None,
                admin_key: None,
            }),
            max_body_bytes: 1024 * 1024,
            request_timeout: Duration::from_secs(5),
            nonces: Arc::new(NonceCache::default()),
            telemetry: Arc::new(TelemetryHub::new()),
            tools,
            mcp_router,
            pipelines,
            limiter: Arc::new(RateLimiter::new(0)),
            probe_limiter: Arc::new(RateLimiter::new(10)),
            beacon,
            llama: Arc::new(LlamaRuntime::new(
                false,
                LlamaBins {
                    server: None,
                    rpc: None,
                },
                0,
                None,
                None,
            )),
            orchestrator: crate::orchestrator::Orchestrator::new(
                cfg.orchestrator.clone(),
                Some(store),
            ),
            ide_workspace: crate::ide::fs::IdeWorkspace::new(dir.path().join("ws")),
            ide_snapshots: Arc::new(crate::ide::patch::IdeSnapshotStore::new()),
            ide_allow_remote: false,
            terminals: Arc::new(crate::ide::terminal::TerminalSessionRegistry::new()),
            tool_approvals: Arc::new(crate::tools::approval::ToolApprovalGate::new()),
            compacting_conversations: Arc::new(Mutex::new(HashSet::new())),
            whois: Arc::new(crate::identity_whois::WhoisCache::from_defaults()),
            triage: Arc::new(crate::control::triage::TriageRegistry::new()),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router_app = app(state);
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router_app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let body: serde_json::Value = reqwest::get(format!("http://{addr}/api/node/identity"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["arch"], std::env::consts::ARCH);
        assert_eq!(body["daemon_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["state"], "online");
        if let Some(ep) = body["advertised_endpoint"].as_str() {
            assert!(
                !ep.contains("0.0.0.0"),
                "unexpected unspecified endpoint: {ep}"
            );
        }
        assert_eq!(body["gpus"].as_array().unwrap().len(), 1);
        assert_eq!(body["gpus"][0]["utilization_percent"], 37.5);
        assert_eq!(body["vram"]["telemetry_available"], true);
        assert_eq!(body["models"], serde_json::json!(["qwen-local"]));
        assert_eq!(body["model_details"].as_array().unwrap().len(), 1);
        assert_eq!(body["model_details"][0]["id"], "qwen-local");
        assert!(body["mcp_tools"].is_array());
        assert!(
            crate::discovery::Beacon::from_bytes(&serde_json::to_vec(&body).unwrap())
                .unwrap()
                .verify()
        );
    }
}
