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
use futures_util::TryStreamExt;
use reqwest::Client;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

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
        let text = resp.text().await.unwrap_or_default();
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
            let text = resp.text().await.unwrap_or_default();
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
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e));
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
        let text = resp.text().await.unwrap_or_default();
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
}
