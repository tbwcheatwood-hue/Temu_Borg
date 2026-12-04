//! HTTP entry for the tool loop.
//!
//! `POST /v1/agent/completions` and `POST /v1/chat/completions` with
//! `"agent": true` run tools here. A chat request without that flag is still
//! proxied unchanged, so clients that execute tools themselves keep working.

use crate::data::gateway::{api_error, ensure_loaded, GatewayState};
use crate::tools::agent::{self, AgentEvent, AgentRequest, ProtocolChoice};
use crate::tools::capability::Protocol;
use crate::tools::infer::{self, InferKind};
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::Stream;
use serde_json::{json, Value};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::warn;

pub async fn handle(State(state): State<GatewayState>, Json(body): Json<Value>) -> Response {
    run(state, body).await
}

pub async fn run(state: GatewayState, mut body: Value) -> Response {
    if !state.tools.enabled() {
        return api_error(StatusCode::SERVICE_UNAVAILABLE, "tool loop is disabled in config");
    }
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
    let workspace = match state.tools.prepare_workspace(body.get("workspace").and_then(|v| v.as_str())) {
        Ok(path) => path,
        Err(message) => return openai(StatusCode::BAD_REQUEST, message),
    };

    let model = match requested.strip_prefix("swarm/") {
        Some(role) => match state.swarm.registry().read().unwrap().candidates_for_role(role).first().map(|m| m.id.clone()) {
            Some(id) => id,
            None => return openai(StatusCode::NOT_FOUND, format!("no model assigned to role {requested}")),
        },
        None => requested,
    };

    let resolved = match resolve(&state, &backend, &model, body.get("openai_base").and_then(|v| v.as_str())).await {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };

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
            .body(Body::from_stream(Sse { rx, closed: false }))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let mut content = String::new();
    let mut protocol_name = String::from("unknown");
    let mut turns = 0usize;
    let mut trace = Vec::new();
    let mut error = None;
    let mut rx = rx;
    while let Some(event) = rx.recv().await {
        match event {
            AgentEvent::ToolRequest { id, name, arguments, status } => {
                trace.push(json!({"id": id, "name": name, "arguments": arguments, "status": status}));
            }
            AgentEvent::ToolResult { id, name, ok, output, .. } => {
                trace.push(json!({"id": id, "name": name, "ok": ok, "output": output, "status": if ok { "ok" } else { "error" }}));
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
            AgentEvent::Text { .. } | AgentEvent::ToolCallDelta { .. } => {}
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
    }))
    .into_response()
}

pub(crate) struct Resolved {
    pub(crate) kind: InferKind,
    pub(crate) name: String,
    guard: Option<ActiveModel>,
}

struct ActiveModel {
    swarm: Arc<crate::control::SwarmControl>,
    node_id: crate::identity::NodeId,
    model: String,
}

impl Drop for ActiveModel {
    fn drop(&mut self) {
        self.swarm.vram_broker().release_active_request(self.node_id, &self.model);
    }
}

#[allow(clippy::result_large_err)]
pub(crate) async fn resolve(state: &GatewayState, backend: &str, model: &str, requested_base: Option<&str>) -> Result<Resolved, Response> {
    match backend {
        "ollama" => Ok(Resolved {
            kind: InferKind::Ollama { base: state.tools.ollama_base().trim_end_matches('/').to_string() },
            name: "ollama".into(),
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
            Ok(Resolved { kind: InferKind::OpenAi { base }, name: "openai".into(), guard: None })
        }
        "swarm" => resolve_swarm(state, model).await,
        other => Err(openai(StatusCode::BAD_REQUEST, format!("unknown backend `{other}`"))),
    }
}

#[allow(clippy::result_large_err)]
async fn resolve_swarm(state: &GatewayState, model: &str) -> Result<Resolved, Response> {
    if let Some(plan) = state.llama.plan_for(model, &state.swarm) {
        if let Some(argv) = plan.argv.as_ref() {
            match state.llama.ensure_started(argv) {
                Ok(()) => {
                    return Ok(Resolved {
                        kind: InferKind::OpenAi { base: format!("http://127.0.0.1:{}", state.llama.listen_port) },
                        name: "llama.cpp".into(),
                        guard: None,
                    });
                }
                Err(e) => warn!(error = %e, "llama.cpp start failed for {model}, falling through to router"),
            }
        } else {
            warn!(reason = %plan.reason, "llama.cpp plan has no argv for {model}, falling through to router");
        }
    }
    let target = state.router.route(model).await.map_err(|e| openai(StatusCode::INTERNAL_SERVER_ERROR, format!("routing error: {e}")))?.ok_or_else(|| {
        openai(StatusCode::NOT_FOUND, format!("no trusted node has model '{model}'"))
    })?;
    ensure_loaded(state, &target, model).await.map_err(|_| openai(StatusCode::SERVICE_UNAVAILABLE, format!("model could not be loaded: {model}")))?;
    state.swarm.vram_broker().record_active_request(target.node_id, model.to_string());
    Ok(Resolved {
        kind: InferKind::OpenAi { base: target.inference_addr.trim_end_matches('/').trim_end_matches("/v1").to_string() },
        name: "swarm".into(),
        guard: Some(ActiveModel {
            swarm: Arc::clone(&state.swarm),
            node_id: target.node_id,
            model: model.to_string(),
        }),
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
                    Ok(json) => format!("data: {json}\n\n"),
                    Err(_) => "data: {\"type\":\"error\",\"message\":\"event encoding failed\"}\n\n".into(),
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
