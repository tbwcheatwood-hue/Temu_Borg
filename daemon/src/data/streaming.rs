//! Data plane: streaming proxy to node LM Studio APIs.
//!
//! Forwards chat-completion requests (streaming + non-streaming) to the
//! selected peer node's LM Studio REST API and relays the response back to
//! the client. The gateway never runs inference itself.
//!
//! Bodies are forwarded as-is and SSE bytes are relayed unchanged, so any
//! OpenAI field the gateway does not model (tools, stop, response_format,
//! usage, tool_calls, ...) survives the round trip.

use crate::data::routing::RouteTarget;
use crate::lms::{LmsError, LmsResult};
use axum::body::Body;
use axum::http::header;
use futures_util::{StreamExt, TryStreamExt};
use reqwest::Client;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Matches the gateway's default request-body limit. A peer must not be able
/// to make this process buffer an unbounded JSON body.
const UPSTREAM_BODY_CAP: usize = 16 * 1024 * 1024;

/// Chat-completion body, forwarded as-is so unknown OpenAI fields survive.
pub type ChatCompletionRequest = serde_json::Value;

/// HTTP client for proxying to remote LM Studio instances.
pub struct ProxyClient {
    /// Non-streaming requests: bounded end to end by the configured timeout.
    client: Client,
    /// Streaming requests: a total timeout would cut long answers, so only the
    /// connection phase is bounded here.
    stream_client: Client,
}

impl ProxyClient {
    pub fn new(request_timeout: Duration) -> Self {
        Self {
            client: Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(request_timeout)
                .build()
                .expect("building proxy client"),
            stream_client: Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                // Silence between chunks, not a cap on the whole answer.
                .read_timeout(request_timeout)
                .build()
                .expect("building proxy stream client"),
        }
    }

    /// Forward a non-streaming chat completion to the target node and return
    /// the upstream JSON unchanged.
    pub async fn chat_completion(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
    ) -> LmsResult<serde_json::Value> {
        let body = Self::body(req, false);
        let url = format!("{}/v1/chat/completions", target.inference_addr);
        let resp = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| LmsError::Unavailable(format!("proxy request failed: {e}")))?;
        let status = resp.status();
        let text = read_capped(resp, UPSTREAM_BODY_CAP).await?;
        if !status.is_success() {
            return Err(LmsError::ApiError(status.as_u16(), text));
        }
        serde_json::from_str(&text).map_err(|e| LmsError::CliError(format!("parse: {e}")))
    }

    /// Forward a streaming chat completion to the target node.
    ///
    /// Returns a byte stream of the upstream SSE events, relayed byte for byte.
    pub async fn stream_chat_completion(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
    ) -> LmsResult<Body> {
        let body = Self::body(req, true);
        let url = format!("{}/v1/chat/completions", target.inference_addr);
        let resp = self
            .stream_client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| LmsError::Unavailable(format!("proxy stream failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            let text = read_capped(resp, UPSTREAM_BODY_CAP).await?;
            return Err(LmsError::ApiError(status.as_u16(), text));
        }

        // Pass the upstream content type through so the client sees
        // `text/event-stream` exactly as LM Studio declared it.
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .cloned()
            .unwrap_or_else(|| header::HeaderValue::from_static("text/event-stream"));
        let upstream = resp
            .bytes_stream()
            .map_err(std::io::Error::other);
        let mut response = axum::http::Response::new(Body::from_stream(upstream));
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-cache"),
        );
        Ok(response.into_body())
    }

    /// Forward an embeddings request unchanged and return the upstream JSON.
    /// This never builds a vector of its own.
    pub async fn embeddings(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
    ) -> LmsResult<serde_json::Value> {
        let url = format!("{}/v1/embeddings", target.inference_addr);
        let resp = self
            .client
            .post(&url)
            .json(req)
            .send()
            .await
            .map_err(|e| LmsError::Unavailable(format!("embeddings proxy failed: {e}")))?;
        let status = resp.status();
        let text = read_capped(resp, UPSTREAM_BODY_CAP).await?;
        if !status.is_success() {
            return Err(LmsError::ApiError(status.as_u16(), text));
        }
        serde_json::from_str(&text).map_err(|e| LmsError::CliError(format!("parse: {e}")))
    }

    /// Request body with `stream` forced to the mode the caller selected.
    fn body(req: &ChatCompletionRequest, stream: bool) -> ChatCompletionRequest {
        let mut body = req.clone();
        body["stream"] = serde_json::json!(stream);
        body
    }
}

/// Reads an upstream body until `max` bytes. A longer body is refused before
/// the rest of it is buffered.
async fn read_capped(resp: reqwest::Response, max: usize) -> LmsResult<String> {
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| LmsError::Unavailable(format!("reading upstream body: {e}")))?;
        if buf.len().saturating_add(chunk.len()) > max {
            return Err(LmsError::CliError(format!("upstream body exceeded {max} bytes")));
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).map_err(|e| LmsError::CliError(format!("upstream body is not utf-8: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_forces_stream_mode_and_keeps_unknown_fields() {
        let req = serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
            "tools": [{"type": "function"}],
            "stop": ["!"],
            "seed": 7,
        });
        let non_stream = ProxyClient::body(&req, false);
        assert_eq!(non_stream["stream"], serde_json::json!(false));
        assert!(non_stream["tools"].is_array());
        assert_eq!(non_stream["stop"][0], "!");
        assert_eq!(non_stream["seed"], 7);
        // The caller's value is left untouched.
        assert_eq!(req["stream"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn embeddings_proxy_returns_upstream_json_and_does_not_invent_vectors() {
        let app = axum::Router::new().route(
            "/v1/embeddings",
            axum::routing::post(|body: axum::Json<serde_json::Value>| async move {
                assert_eq!(body["model"], "embed");
                axum::Json(serde_json::json!({
                    "object": "list",
                    "data": [{ "embedding": [0.25, 0.5], "index": 0 }]
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let proxy = ProxyClient::new(Duration::from_secs(5));
        let target = RouteTarget {
            node_id: crate::identity::NodeId::from_bytes([1u8; 32]),
            inference_addr: format!("http://{addr}"),
            api_addr: addr,
            model: "embed".into(),
            mode: crate::data::routing::RoutingMode::ModelAffinity,
            score: 1.0,
            reason: "test".into(),
        };
        let got = proxy
            .embeddings(&target, &serde_json::json!({"model": "embed", "input": "hi"}))
            .await
            .unwrap();
        assert_eq!(got["data"][0]["embedding"][0], 0.25);
        assert_eq!(got["data"][0]["embedding"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_upstream_body_past_the_cap_is_refused() {
        let pad = "a".repeat(UPSTREAM_BODY_CAP);
        let payload = format!("{{\"pad\":\"{pad}\"}}");
        let app = axum::Router::new().route(
            "/v1/embeddings",
            axum::routing::post(move || {
                let payload = payload.clone();
                async move { payload }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let proxy = ProxyClient::new(Duration::from_secs(5));
        let err = proxy
            .embeddings(&target(addr), &serde_json::json!({"model": "embed", "input": "hi"}))
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("exceeded"), "{text}");
        assert!(text.len() < 500, "error kept the upstream body: {} bytes", text.len());
    }

    #[tokio::test]
    async fn a_quiet_upstream_stream_stops_at_the_idle_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let proxy = ProxyClient::new(Duration::from_millis(200));
        let started = std::time::Instant::now();
        let result = proxy
            .stream_chat_completion(&target(addr), &serde_json::json!({"model": "m", "messages": []}))
            .await;
        assert!(result.is_err(), "a silent upstream stream was treated as open");
        assert!(started.elapsed() < Duration::from_secs(2), "waited {:?}", started.elapsed());
    }

    fn target(addr: std::net::SocketAddr) -> RouteTarget {
        RouteTarget {
            node_id: crate::identity::NodeId::from_bytes([1u8; 32]),
            inference_addr: format!("http://{addr}"),
            api_addr: addr,
            model: "embed".into(),
            mode: crate::data::routing::RoutingMode::ModelAffinity,
            score: 1.0,
            reason: "test".into(),
        }
    }
}
