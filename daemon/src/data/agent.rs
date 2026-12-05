//! HTTP entry for the tool loop.
//!
//! `POST /v1/agent/completions` and `POST /v1/chat/completions` with
//! `"agent": true` run tools here. A chat request without that flag is still
//! proxied unchanged, so clients that execute tools themselves keep working.

use crate::data::gateway::{api_error, ensure_loaded, GatewayState};
use crate::tools::agent::{self, AgentEvent, AgentRequest, ApprovalContext, ProtocolChoice};
use crate::tools::approval::{ApprovalError, DEFAULT_APPROVAL_TIMEOUT};
use crate::tools::capability::Protocol;
use crate::tools::infer::{self, InferKind};
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{json, Value};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::warn;

pub async fn handle(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let header_session = headers
        .get("x-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    run_with_session(state, header_session, body).await
}

pub async fn run(state: GatewayState, body: Value) -> Response {
    run_with_session(state, None, body).await
}

pub async fn run_with_session(
    state: GatewayState,
    header_session: Option<String>,
    mut body: Value,
) -> Response {
    if !state.tools.enabled() {
        return api_error(StatusCode::SERVICE_UNAVAILABLE, "tool loop is disabled in config");
    }
    let session_id = body
        .as_object_mut()
        .and_then(|obj| obj.remove("session_id"))
        .and_then(|v| v.as_str().map(str::trim).map(str::to_string))
        .filter(|s| !s.is_empty())
        .or(header_session)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if let Some(object) = body.as_object_mut() {
        object.remove("agent");
    }
    let requested = match body.get("model").and_then(|v| v.as_str()).filter(|m| !m.is_empty()) {
        Some(model) => model.to_string(),
        None => return openai(StatusCode::BAD_REQUEST, "missing field `model`"),
    };
    let messages = match body.get("messages").and_then(|v| v.as_array()) {
        Some(messages) if !messages.is_empty() => messages.clone(),
        _ => return openai(StatusCode::BAD_REQUEST, "missing field `messages`"),
    };
    let protocol = match body.get("protocol").and_then(|v| v.as_str()).unwrap_or("auto") {
        "auto" => ProtocolChoice::Auto,
        "native" => ProtocolChoice::Fixed(Protocol::Native),
        "assisted" | "text" => ProtocolChoice::Fixed(Protocol::Assisted),
        other => return openai(StatusCode::BAD_REQUEST, format!("unknown protocol `{other}`")),
    };
    let backend = body.get("backend").and_then(|v| v.as_str()).unwrap_or("swarm").to_string();
    let stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let temperature = body.get("temperature").and_then(|v| v.as_f64());
    let max_tokens = body.get("max_tokens").and_then(|v| v.as_u64());
    let ide_mode = match crate::tools::ide_loop::IdeMode::parse(body.get("mode").and_then(|v| v.as_str()).unwrap_or("legacy")) {
        Ok(mode) => mode,
        Err(message) => return openai(StatusCode::BAD_REQUEST, message),
    };
    let max_steps = body.get("max_steps").and_then(|v| v.as_u64()).map(|n| n as usize).unwrap_or(match ide_mode {
        crate::tools::ide_loop::IdeMode::Agent => 25,
        crate::tools::ide_loop::IdeMode::Ask | crate::tools::ide_loop::IdeMode::Plan => 8,
        crate::tools::ide_loop::IdeMode::Legacy => 0,
    });
    let diff_review = body.get("diff_review").and_then(|v| v.as_bool()).unwrap_or_else(|| state.orchestrator.wants_diff_review());
    let explicit_workspace = body.get("workspace").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
    let workspace = if explicit_workspace.is_none() && !matches!(ide_mode, crate::tools::ide_loop::IdeMode::Legacy) {
        let root = state.ide_workspace.root();
        let _ = std::fs::create_dir_all(&root);
        root
    } else {
        match state.tools.prepare_workspace(explicit_workspace) {
            Ok(path) => path,
            Err(message) => return openai(StatusCode::BAD_REQUEST, message),
        }
    };

    let model = match requested.strip_prefix("swarm/") {
        Some(role) => match state.swarm.registry().read().unwrap().candidates_for_role(role).first().map(|m| m.id.clone()) {
            Some(id) => id,
            None => return openai(StatusCode::NOT_FOUND, format!("no model assigned to role {requested}")),
        },
        None => requested,
    };

    let resolved = match resolve_with_affinity(&state, &backend, &model, body.get("openai_base").and_then(|v| v.as_str()), Some(&session_id)).await {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };

    let execution_id = uuid::Uuid::new_v4().to_string();
    let request = AgentRequest {
        model: model.clone(),
        kind: resolved.kind,
        backend_name: resolved.name,
        protocol,
        messages,
        workspace,
        temperature,
        max_tokens,
        timeout: state.request_timeout,
        need_artifact: false,
        approval: Some(ApprovalContext {
            gate: Arc::clone(&state.tool_approvals),
            session_id: session_id.clone(),
            execution_id: execution_id.clone(),
            timeout: DEFAULT_APPROVAL_TIMEOUT,
        }),
        node_id: resolved.node_id,
        node_name: resolved.node_name,
        ide_mode,
        max_steps,
        diff_review,
    };
    let (tx, rx) = mpsc::channel(128);
    let tools = Arc::clone(&state.tools);
    let guard = resolved.guard;
    tokio::spawn(async move {
        let _guard = guard;
        agent::run(tools.as_ref(), request, tx).await;
    });

    if stream {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .header("x-accel-buffering", "no")
            .body(Body::from_stream(Sse { rx, closed: false }))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let mut content = String::new();
    let mut protocol_name = String::from("unknown");
    let mut turns = 0usize;
    let mut trace = Vec::new();
    let mut error = None;
    let mut telemetry_snapshot: Option<Value> = None;
    let mut rx = rx;
    while let Some(event) = rx.recv().await {
        match event {
            AgentEvent::ToolRequest { id, name, arguments, status } => {
                trace.push(json!({"id": id, "name": name, "arguments": arguments, "status": status}));
            }
            AgentEvent::ToolResult { id, name, ok, output, .. } => {
                trace.push(json!({"id": id, "name": name, "ok": ok, "output": output, "status": if ok { "ok" } else { "error" }}));
            }
            AgentEvent::Telemetry {
                scope,
                node_id,
                node_name,
                model,
                tokens_generated,
                tokens_per_sec,
                ttft_ms,
                total_duration_ms,
                tool_duration_ms,
                final_sample,
            } => {
                if final_sample || telemetry_snapshot.is_none() {
                    telemetry_snapshot = Some(json!({
                        "scope": scope,
                        "node_id": node_id,
                        "node_name": node_name,
                        "model": model,
                        "tokens_generated": tokens_generated,
                        "tokens_per_sec": tokens_per_sec,
                        "ttft_ms": ttft_ms,
                        "total_duration_ms": total_duration_ms,
                        "tool_duration_ms": tool_duration_ms,
                    }));
                }
            }
            AgentEvent::Error { message } => error = Some(message),
            AgentEvent::Done { content: text, turns: n, protocol } => {
                content = text;
                turns = n;
                protocol_name = protocol;
            }
            AgentEvent::Status { protocol, .. } => {
                if protocol != "probing" {
                    protocol_name = protocol;
                }
            }
            AgentEvent::Text { .. }
            | AgentEvent::ToolCallDelta { .. }
            | AgentEvent::ToolStart { .. }
            | AgentEvent::ToolApprovalRequired { .. }
            | AgentEvent::ToolError { .. }
            | AgentEvent::PhaseChange { .. }
            | AgentEvent::PlanReady { .. }
            | AgentEvent::FileChanged { .. }
            | AgentEvent::VerifyResult { .. }
            | AgentEvent::CheckpointCreated { .. }
            | AgentEvent::TurnComplete { .. } => {}
        }
    }
    Json(json!({
        "object": "agent.completion",
        "model": model,
        "protocol": protocol_name,
        "turns": turns,
        "error": error,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": content}, "finish_reason": "stop"}],
        "tool_trace": trace,
        "telemetry": telemetry_snapshot,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct ResolveApprovalBody {
    pub session_id: String,
    pub approved: bool,
}

pub async fn resolve_approval(
    State(state): State<GatewayState>,
    Path(approval_id): Path<String>,
    Json(body): Json<ResolveApprovalBody>,
) -> Response {
    let session_id = body.session_id.trim();
    if session_id.is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "session_id is required");
    }
    match state.tool_approvals.resolve(&approval_id, session_id, body.approved) {
        Ok(decision) => Json(json!({
            "ok": true,
            "approval_id": approval_id,
            "decision": decision,
        }))
        .into_response(),
        Err(ApprovalError::UnauthorizedSession) => {
            api_error(StatusCode::FORBIDDEN, "session is not authorized to resolve this approval")
        }
        Err(ApprovalError::AlreadyResolved) => {
            api_error(StatusCode::CONFLICT, "approval request already resolved")
        }
        Err(ApprovalError::Expired) => {
            api_error(StatusCode::GONE, "approval request expired")
        }
        Err(ApprovalError::NotFound) => {
            api_error(StatusCode::NOT_FOUND, "approval request not found")
        }
    }
}

pub(crate) struct Resolved {
    pub(crate) kind: InferKind,
    pub(crate) name: String,
    pub(crate) node_id: Option<String>,
    pub(crate) node_name: Option<String>,
    guard: Option<crate::control::vram_broker::ActiveRequestGuard>,
}

#[allow(clippy::result_large_err)]
pub(crate) async fn resolve(state: &GatewayState, backend: &str, model: &str, requested_base: Option<&str>) -> Result<Resolved, Response> {
    resolve_with_affinity(state, backend, model, requested_base, None).await
}

#[allow(clippy::result_large_err)]
pub(crate) async fn resolve_with_affinity(
    state: &GatewayState,
    backend: &str,
    model: &str,
    requested_base: Option<&str>,
    affinity_key: Option<&str>,
) -> Result<Resolved, Response> {
    match backend {
        "ollama" => Ok(Resolved {
            kind: InferKind::Ollama { base: state.tools.ollama_base().trim_end_matches('/').to_string() },
            name: "ollama".into(),
            node_id: Some(state.swarm.identity().to_hex()),
            node_name: state.swarm.node_info(&state.swarm.identity()).map(|n| n.name),
            guard: None,
        }),
        "openai" => {
            let base = match requested_base.filter(|s| !s.is_empty()) {
                Some(base) if infer::loopback_base(base) => base.trim_end_matches('/').to_string(),
                Some(_) => return Err(openai(StatusCode::BAD_REQUEST, "openai_base must be a loopback URL")),
                None => state
                    .tools
                    .openai_base()
                    .map(|s| s.trim_end_matches('/').to_string())
                    .ok_or_else(|| openai(StatusCode::BAD_REQUEST, "tools.openai_base is not set"))?,
            };
            Ok(Resolved {
                kind: InferKind::OpenAi { base },
                name: "openai".into(),
                node_id: Some(state.swarm.identity().to_hex()),
                node_name: state.swarm.node_info(&state.swarm.identity()).map(|n| n.name),
                guard: None,
            })
        }
        "swarm" => resolve_swarm(state, model, affinity_key).await,
        other => Err(openai(StatusCode::BAD_REQUEST, format!("unknown backend `{other}`"))),
    }
}

#[allow(clippy::result_large_err)]
async fn resolve_swarm(state: &GatewayState, model: &str, affinity_key: Option<&str>) -> Result<Resolved, Response> {
    if let Some(plan) = state.llama.plan_for(model, &state.swarm) {
        if let Some(argv) = plan.argv.as_ref() {
            match state.llama.ensure_started(argv) {
                Ok(()) => {
                    return Ok(Resolved {
                        kind: InferKind::OpenAi { base: format!("http://127.0.0.1:{}", state.llama.listen_port) },
                        name: "llama.cpp".into(),
                        node_id: Some(state.swarm.identity().to_hex()),
                        node_name: state.swarm.node_info(&state.swarm.identity()).map(|n| n.name),
                        guard: None,
                    });
                }
                Err(e) => warn!(error = %e, "llama.cpp start failed for {model}, falling through to router"),
            }
        } else {
            warn!(reason = %plan.reason, "llama.cpp plan has no argv for {model}, falling through to router");
        }
    }
    let opts = crate::data::routing::RouteOptions {
        affinity_key: affinity_key.map(str::to_string),
        ..Default::default()
    };
    let (target, guard) = state
        .router
        .route_and_reserve(model, opts)
        .await
        .map_err(|e| openai(StatusCode::INTERNAL_SERVER_ERROR, format!("routing error: {e}")))?
        .ok_or_else(|| openai(StatusCode::NOT_FOUND, format!("no trusted node has model '{model}'")))?;
    if let Err(err) = ensure_loaded(state, &target, model).await {
        drop(guard);
        return Err(err);
    }
    let node_name = state.swarm.node_info(&target.node_id).map(|n| n.name);
    let base = target.inference_addr.trim_end_matches('/').trim_end_matches("/v1").to_string();
    let kind = if target.via_gateway {
        InferKind::SwarmGateway {
            base,
            node_client: Arc::clone(&state.node_client),
        }
    } else {
        InferKind::OpenAi { base }
    };
    Ok(Resolved {
        kind,
        name: "swarm".into(),
        node_id: Some(target.node_id.to_hex()),
        node_name,
        guard: Some(guard),
    })
}

fn openai(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({"error": {"message": message.into(), "type": "invalid_request_error", "code": status.as_u16()}})),
    )
        .into_response()
}

struct Sse {
    rx: mpsc::Receiver<AgentEvent>,
    closed: bool,
}

impl Stream for Sse {
    type Item = Result<axum::body::Bytes, std::io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.closed {
            return Poll::Ready(None);
        }
        match Pin::new(&mut this.rx).poll_recv(cx) {
            Poll::Ready(Some(event)) => {
                let line = match serde_json::to_string(&event) {
                    Ok(json) => crate::data::streaming::format_sse(&json),
                    Err(_) => crate::data::streaming::format_sse("{\"type\":\"error\",\"message\":\"event encoding failed\"}"),
                };
                Poll::Ready(Some(Ok(axum::body::Bytes::from(line))))
            }
            Poll::Ready(None) => {
                this.closed = true;
                Poll::Ready(Some(Ok(axum::body::Bytes::from("data: [DONE]\n\n"))))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// A QR PNG the tool loop already wrote. The name has to be `qr-` plus hex.
/// Nothing else in the workspace is readable here.
pub async fn workspace_png(State(state): State<GatewayState>, Path(name): Path<String>) -> Response {
    if !qr_file_name(&name) {
        return api_error(StatusCode::NOT_FOUND, "workspace file not found");
    }
    let Some(path) = find_qr(state.tools.workspace_root(), &name) else {
        return api_error(StatusCode::NOT_FOUND, "workspace file not found");
    };
    match std::fs::read(&path) {
        Ok(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/png")
            .header(header::CACHE_CONTROL, "private, max-age=3600")
            .body(Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Err(_) => api_error(StatusCode::NOT_FOUND, "workspace file not found"),
    }
}

fn qr_file_name(name: &str) -> bool {
    let Some(hex) = name.strip_prefix("qr-").and_then(|rest| rest.strip_suffix(".png")) else {
        return false;
    };
    !hex.is_empty() && hex.chars().all(|ch| ch.is_ascii_hexdigit())
}

fn find_qr(root: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    let root = std::fs::canonicalize(root).ok()?;
    let mut candidates = vec![root.join(name)];
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                candidates.push(entry.path().join(name));
            }
        }
    }
    candidates.into_iter().find(|path| {
        path.is_file() && std::fs::canonicalize(path).ok().is_some_and(|real| real.starts_with(&root))
    })
}

pub async fn ollama_models(State(state): State<GatewayState>) -> Response {
    let url = format!("{}/api/tags", state.tools.ollama_base().trim_end_matches('/'));
    match state.tools.http().get(url).timeout(Duration::from_secs(5)).send().await {
        Ok(response) if response.status().is_success() => {
            let value = response.json::<Value>().await.unwrap_or_else(|_| json!({"models": []}));
            Json(value).into_response()
        }
        Ok(response) => api_error(StatusCode::BAD_GATEWAY, format!("ollama HTTP {}", response.status().as_u16())),
        Err(error) => api_error(StatusCode::BAD_GATEWAY, format!("ollama unreachable: {error}")),
    }
}

pub async fn list_capabilities(State(state): State<GatewayState>) -> Response {
    Json(json!({"capabilities": state.tools.book().list()})).into_response()
}

pub async fn set_capability(State(state): State<GatewayState>, Json(body): Json<Value>) -> Response {
    let Some(model) = body.get("model").and_then(|v| v.as_str()).filter(|m| !m.is_empty()) else {
        return api_error(StatusCode::BAD_REQUEST, "missing field `model`");
    };
    let protocol = match body.get("protocol").and_then(|v| v.as_str()) {
        None | Some("") | Some("auto") => None,
        Some(text) => match Protocol::parse(text) {
            Some(protocol) => Some(protocol),
            None => return api_error(StatusCode::BAD_REQUEST, "protocol must be native, assisted, or auto"),
        },
    };
    state.tools.book().set_manual(model, protocol);
    if let Some(protocol) = protocol {
        state.tools.note_registry_capability(model, protocol == Protocol::Native);
    }
    Json(json!({"model": model, "protocol": protocol.map(|p| p.as_str()).unwrap_or("auto")})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_hex_qr_name_is_readable() {
        assert!(qr_file_name("qr-5ad752e79d45c383.png"));
        assert!(!qr_file_name("../qr-abc.png"));
        assert!(!qr_file_name("qr-abc.txt"));
        assert!(!qr_file_name("notes.png"));
        assert!(!qr_file_name("qr-.png"));
    }
}
