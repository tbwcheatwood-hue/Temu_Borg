//! Data plane: OpenAI-compatible gateway HTTP server.
//!
//! Routes incoming chat-completion requests to the best swarm node and
//! proxies the response (streaming or non-streaming) back to the client.

use crate::control::SwarmControl;
use crate::data::routing::{RouteTarget, Router};
use crate::data::streaming::{ChatCompletionRequest, CompletionResponse, ProxyClient};
use axum::{
    body::Body,
    extract::State,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router as AxumRouter,
};
use futures_util::StreamExt;
use std::sync::RwLock;
use std::sync::Arc;
use tower_http::trace::TraceLayer;
use tracing;

/// OpenAI-compatible gateway facade. Holds a reference to the control plane.
pub struct OpenAIGateway {
    control: RwLock<Option<Arc<SwarmControl>>>,
}

impl OpenAIGateway {
    pub fn new() -> Self {
        Self {
            control: RwLock::new(None),
        }
    }

    pub fn set_control(&self, control: Arc<SwarmControl>) {
        *self.control.write().unwrap() = Some(control);
    }

    pub fn control(&self) -> Option<Arc<SwarmControl>> {
        self.control.read().unwrap().clone()
    }
}

/// Shared gateway state.
#[derive(Clone)]
pub struct GatewayState {
    pub gateway: Arc<crate::data::OpenAIGateway>,
    pub swarm: Arc<SwarmControl>,
    pub router: Arc<Router>,
    pub proxy: Arc<ProxyClient>,
}

/// Build the Axum router for the OpenAI-compatible gateway.
pub fn app(
    gateway: Arc<crate::data::OpenAIGateway>,
    swarm: Arc<SwarmControl>,
    router: Arc<Router>,
    proxy: Arc<ProxyClient>,
) -> AxumRouter {
    let state = GatewayState {
        gateway,
        swarm,
        router,
        proxy,
    };
    AxumRouter::new()
        .route("/", get(root_redirect))
        .route("/health", get(health))
        .route("/v1/models", get(list_models))
        .route(
            "/v1/chat/completions",
            post(chat_completions),
        )
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn root_redirect() -> axum::response::Redirect {
    axum::response::Redirect::to("/health")
}

async fn health(State(_state): State<GatewayState>) -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({
        "status": "ok",
        "service": "lm-swarm-gateway",
        "endpoint": "/v1"
    }))
}

async fn list_models(State(state): State<GatewayState>) -> axum::Json<serde_json::Value> {
    // Aggregate models from local registry + peers.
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
                "loaded": m.load_state == crate::registry::LoadState::Loaded,
                "node": m.host_node.map(|n| n.to_hex()).unwrap_or_default(),
            })
        })
        .collect();
    axum::Json(serde_json::json!({
        "object": "list",
        "data": models
    }))
}

async fn chat_completions(
    State(state): State<GatewayState>,
    axum::extract::Json(req): axum::extract::Json<ChatCompletionRequest>,
) -> Result<Response, (StatusCode, axum::Json<serde_json::Value>)> {
    // Route to the best node for the requested model.
    let route = state
        .router
        .route(&req.model)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(serde_json::json!({
                    "error": {"message": format!("routing error: {e}"), "type": "server_error", "code": 500}
                })),
            )
        })?;

    let target = route.ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({
                "error": {"message": format!("no node available for model {}", req.model), "type": "unavailable", "code": 503}
            })),
        )
    })?;

    tracing::info!(
        model = %req.model,
        node = %target.node_id,
        mode = ?target.mode,
        score = target.score,
        "routing request"
    );

    // Record routing decision in persistent log.
    let _ = state
        .swarm
        .store()
        .record_routing_decision(
            &format!("{:?}", std::time::SystemTime::now()),
            &req.model,
            &target.node_id,
            target.score,
            &target.reason,
        );

    if req.stream {
        stream_response(state.proxy, target, req).await
    } else {
        complete_response(state.proxy, target, req).await
    }
}

async fn complete_response(
    proxy: Arc<ProxyClient>,
    target: RouteTarget,
    req: ChatCompletionRequest,
) -> Result<Response, (StatusCode, axum::Json<serde_json::Value>)> {
    let resp = proxy
        .chat_completion(&target, &req)
        .await
        .map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                axum::Json(serde_json::json!({
                    "error": {"message": format!("inference failed: {e}"), "type": "gateway_error", "code": 502}
                })),
            )
        })?;
    Ok(axum::Json(serde_json::json!({
        "id": resp.id,
        "object": "chat.completion",
        "created": resp.created,
        "model": resp.model,
        "choices": resp.choices,
        "usage": resp.usage
    })).into_response())
}

async fn stream_response(
    proxy: Arc<ProxyClient>,
    target: RouteTarget,
    req: ChatCompletionRequest,
) -> Result<Response, (StatusCode, axum::Json<serde_json::Value>)> {
    let stream = proxy
        .stream_chat_completion(&target, &req)
        .await
        .map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                axum::Json(serde_json::json!({
                    "error": {"message": format!("streaming failed: {e}"), "type": "gateway_error", "code": 502}
                })),
            )
        })?;

    // Chunks are already SSE-formatted (`data: ...\n\n`) by the proxy; pass through.
    let sse_stream = stream.map(|r| r.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string())));
    let body = Body::from_stream(sse_stream);

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .body(body)
        .unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_request_serializes() {
        let req = ChatCompletionRequest {
            model: "llama-3.1-8b".into(),
            messages: vec![serde_json::json!({"role": "user", "content": "hi"})],
            stream: true,
            temperature: Some(0.7),
            top_p: None,
            top_k: None,
            max_tokens: Some(128),
            seed: None,
        };
        let s = serde_json::to_string(&req).unwrap();
        assert!(s.contains("llama-3.1-8b"));
    }
}
