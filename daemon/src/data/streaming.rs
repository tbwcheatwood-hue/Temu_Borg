//! Data plane: streaming proxy to node LM Studio APIs.
//!
//! Forwards chat-completion requests (streaming + non-streaming) to the
//! selected peer node's LM Studio REST API and relays the response back to
//! the client. The gateway never runs inference itself.
//!
//! Bodies are forwarded as-is and SSE bytes are relayed unchanged, so any
//! OpenAI field the gateway does not model (tools, stop, response_format,
//! usage, tool_calls, ...) survives the round trip.

use crate::control::SwarmControl;
use crate::control::swarm_broker::NodeClient;
use crate::data::routing::RouteTarget;
use crate::lms::{LmsError, LmsResult};
use axum::body::Body;
use axum::http::header;
use futures_util::{StreamExt, TryStreamExt};
use reqwest::Client;
use std::net::SocketAddr;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const TCP_KEEPALIVE: Duration = Duration::from_secs(15);

/// Event names the IDE timeline consumes. `format_sse` references the list so it stays part of the wire contract.
pub const IDE_EVENTS: &[&str] = &[
    "phase_change",
    "plan_ready",
    "tool_start",
    "tool_result",
    "file_changed",
    "verify_result",
    "checkpoint_created",
    "turn_complete",
];

pub fn format_sse(payload: &str) -> String {
    let _ = IDE_EVENTS.len();
    format!("data: {payload}\n\n")
}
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
                .tcp_keepalive(TCP_KEEPALIVE)
                .timeout(request_timeout)
                .build()
                .expect("building proxy client"),
            stream_client: Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .tcp_keepalive(TCP_KEEPALIVE)
                // Silence between chunks, not a cap on the whole answer.
                .read_timeout(request_timeout)
                .build()
                .expect("building proxy stream client"),
        }
    }

    async fn post_with_connect_failover(
        client: &Client,
        target: &RouteTarget,
        suffix: &str,
        body: &ChatCompletionRequest,
        swarm: Option<&SwarmControl>,
        node_client: Option<&NodeClient>,
    ) -> LmsResult<reqwest::Response> {
        let mut attempts: Vec<(&str, Option<SocketAddr>)> =
            Vec::with_capacity(1 + target.backup_inference_addrs.len());
        attempts.push((
            target.inference_addr.as_str(),
            target.selected_endpoint.or(Some(target.api_addr)),
        ));
        for (idx, backup) in target.backup_inference_addrs.iter().enumerate() {
            if backup != &target.inference_addr {
                attempts.push((backup.as_str(), target.backup_api_addrs.get(idx).copied()));
            }
        }
        let body_bytes = serde_json::to_vec(body)
            .map_err(|e| LmsError::CliError(format!("serialize request: {e}")))?;
        let mut last_err = None;
        let mut had_connect_failure = false;
        for (idx, (base, ep_addr)) in attempts.iter().enumerate() {
            let url = format!("{base}{suffix}");
            let mut req = client
                .post(&url)
                .header(reqwest::header::CONTENT_TYPE, "application/json");
            if target.via_gateway {
                req = req.header("x-swarm-local-only", "1");
                if let Some(nc) = node_client
                    && let Ok(sig_headers) = nc.sign_headers("POST", suffix, &body_bytes)
                {
                    req = req.headers(sig_headers);
                }
            }
            match req.body(body_bytes.clone()).send().await {
                Ok(resp) => {
                    if had_connect_failure && let (Some(swarm), Some(ep)) = (swarm, *ep_addr) {
                        swarm.record_endpoint_observation(
                            target.node_id,
                            ep,
                            true,
                            None,
                            None,
                            None,
                            None,
                            None,
                        );
                    }
                    return Ok(resp);
                }
                Err(e) => {
                    if e.is_connect() {
                        had_connect_failure = true;
                        if let (Some(swarm), Some(ep)) = (swarm, *ep_addr) {
                            swarm.record_endpoint_observation(
                                target.node_id,
                                ep,
                                false,
                                None,
                                None,
                                None,
                                None,
                                Some(e.to_string()),
                            );
                        }
                    }
                    // Only fail over when the TCP connection itself failed before
                    // any request bytes were processed by the peer, preventing
                    // duplicate executions.
                    let can_retry = e.is_connect() && idx + 1 < attempts.len();
                    last_err = Some(e);
                    if !can_retry {
                        break;
                    }
                }
            }
        }
        let err = last_err.expect("at least one attempt");
        Err(LmsError::Unavailable(format!(
            "proxy request failed: {err}"
        )))
    }

    /// Forward a non-streaming chat completion to the target node and return
    /// the upstream JSON unchanged.
    pub async fn chat_completion(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
    ) -> LmsResult<serde_json::Value> {
        self.chat_completion_inner(target, req, None, None).await
    }

    /// Forward a non-streaming chat completion, reporting any connect failover
    /// outcomes back into `swarm` so future routing avoids the failed path.
    pub async fn chat_completion_reporting(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
        swarm: &SwarmControl,
    ) -> LmsResult<serde_json::Value> {
        self.chat_completion_inner(target, req, Some(swarm), None)
            .await
    }

    /// Forward a non-streaming chat completion, signing `:8080` gateway hops when `target.via_gateway` is set.
    pub async fn chat_completion_via(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
        swarm: &SwarmControl,
        node_client: &NodeClient,
    ) -> LmsResult<serde_json::Value> {
        self.chat_completion_inner(target, req, Some(swarm), Some(node_client))
            .await
    }

    async fn chat_completion_inner(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
        swarm: Option<&SwarmControl>,
        node_client: Option<&NodeClient>,
    ) -> LmsResult<serde_json::Value> {
        let body = Self::body(req, false);
        let resp = Self::post_with_connect_failover(
            &self.client,
            target,
            "/v1/chat/completions",
            &body,
            swarm,
            node_client,
        )
        .await?;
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
        self.stream_chat_completion_inner(target, req, None, None)
            .await
    }

    /// Forward a streaming chat completion, reporting connect failover outcomes
    /// back into `swarm`.
    pub async fn stream_chat_completion_reporting(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
        swarm: &SwarmControl,
    ) -> LmsResult<Body> {
        self.stream_chat_completion_inner(target, req, Some(swarm), None)
            .await
    }

    /// Forward a streaming chat completion, signing `:8080` gateway hops when `target.via_gateway` is set.
    pub async fn stream_chat_completion_via(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
        swarm: &SwarmControl,
        node_client: &NodeClient,
    ) -> LmsResult<Body> {
        self.stream_chat_completion_inner(target, req, Some(swarm), Some(node_client))
            .await
    }

    async fn stream_chat_completion_inner(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
        swarm: Option<&SwarmControl>,
        node_client: Option<&NodeClient>,
    ) -> LmsResult<Body> {
        let body = Self::body(req, true);
        let resp = Self::post_with_connect_failover(
            &self.stream_client,
            target,
            "/v1/chat/completions",
            &body,
            swarm,
            node_client,
        )
        .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = read_capped(resp, UPSTREAM_BODY_CAP).await?;
            return Err(LmsError::ApiError(status.as_u16(), text));
        }

        let _ = resp.headers().get(header::CONTENT_TYPE);
        // A drop before the first byte is a failed attempt. Once any byte has
        // been produced, the caller must not retry onto another node.
        let mut upstream = resp.bytes_stream();
        let first = loop {
            match upstream.next().await {
                None => {
                    return Err(LmsError::Unavailable(
                        "upstream closed before the first token".into(),
                    ));
                }
                Some(Err(error)) => {
                    return Err(LmsError::Unavailable(format!(
                        "upstream dropped before the first token: {error}"
                    )));
                }
                Some(Ok(chunk)) if chunk.is_empty() => continue,
                Some(Ok(chunk)) => break chunk,
            }
        };
        let head = futures_util::stream::once(async move { Ok::<_, std::io::Error>(first) });
        let rest = upstream.map_err(std::io::Error::other);
        Ok(Body::from_stream(head.chain(rest)))
    }

    /// Forward an embeddings request unchanged and return the upstream JSON.
    /// This never builds a vector of its own.
    pub async fn embeddings(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
    ) -> LmsResult<serde_json::Value> {
        self.embeddings_inner(target, req, None, None).await
    }

    /// Forward an embeddings request, reporting connect failover outcomes
    /// back into `swarm`.
    pub async fn embeddings_reporting(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
        swarm: &SwarmControl,
    ) -> LmsResult<serde_json::Value> {
        self.embeddings_inner(target, req, Some(swarm), None).await
    }

    /// Forward an embeddings request, signing `:8080` gateway hops when `target.via_gateway` is set.
    pub async fn embeddings_via(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
        swarm: &SwarmControl,
        node_client: &NodeClient,
    ) -> LmsResult<serde_json::Value> {
        self.embeddings_inner(target, req, Some(swarm), Some(node_client))
            .await
    }

    async fn embeddings_inner(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
        swarm: Option<&SwarmControl>,
        node_client: Option<&NodeClient>,
    ) -> LmsResult<serde_json::Value> {
        let resp = Self::post_with_connect_failover(
            &self.client,
            target,
            "/v1/embeddings",
            req,
            swarm,
            node_client,
        )
        .await?;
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
        let chunk =
            chunk.map_err(|e| LmsError::Unavailable(format!("reading upstream body: {e}")))?;
        if buf.len().saturating_add(chunk.len()) > max {
            return Err(LmsError::CliError(format!(
                "upstream body exceeded {max} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf)
        .map_err(|e| LmsError::CliError(format!("upstream body is not utf-8: {e}")))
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
            backup_inference_addrs: Vec::new(),
            backup_api_addrs: Vec::new(),
            selected_endpoint: Some(addr),
            model: "embed".into(),
            mode: crate::data::routing::RoutingMode::ModelAffinity,
            score: 1.0,
            reason: "test".into(),
            via_gateway: false,
            affinity_hit: false,
            warm: true,
            link_penalty: None,
            prefix_cache_hit: false,
        };
        let got = proxy
            .embeddings(
                &target,
                &serde_json::json!({"model": "embed", "input": "hi"}),
            )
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
            .embeddings(
                &target(addr),
                &serde_json::json!({"model": "embed", "input": "hi"}),
            )
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("exceeded"), "{text}");
        assert!(
            text.len() < 500,
            "error kept the upstream body: {} bytes",
            text.len()
        );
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
            .stream_chat_completion(
                &target(addr),
                &serde_json::json!({"model": "m", "messages": []}),
            )
            .await;
        assert!(
            result.is_err(),
            "a silent upstream stream was treated as open"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "waited {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn sse_proxy_forwards_first_chunk_incrementally_before_stream_ends() {
        let notify = std::sync::Arc::new(tokio::sync::Notify::new());
        let notify_srv = std::sync::Arc::clone(&notify);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move || {
                let gate = std::sync::Arc::clone(&notify_srv);
                async move {
                    let s = async_stream_chunks(gate);
                    axum::http::Response::builder()
                        .status(axum::http::StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from_stream(s))
                        .unwrap()
                }
            }),
        );
        fn async_stream_chunks(
            gate: std::sync::Arc<tokio::sync::Notify>,
        ) -> impl futures_util::Stream<Item = Result<axum::body::Bytes, std::io::Error>> + Send + 'static
        {
            futures_util::stream::unfold((0u8, Some(gate)), |(step, gate)| async move {
                match step {
                    0 => Some((
                        Ok(axum::body::Bytes::from(
                            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
                        )),
                        (1, gate),
                    )),
                    1 => {
                        if let Some(g) = gate {
                            g.notified().await;
                        }
                        Some((Ok(axum::body::Bytes::from("data: [DONE]\n\n")), (2, None)))
                    }
                    _ => None,
                }
            })
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let proxy = ProxyClient::new(Duration::from_secs(5));
        let body = proxy
            .stream_chat_completion(
                &target(addr),
                &serde_json::json!({"model": "m", "messages": []}),
            )
            .await
            .unwrap();
        let mut stream = body.into_data_stream();

        // First chunk MUST arrive immediately while upstream is still blocked on `notify`.
        let first = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .expect("first SSE chunk must stream without buffering")
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&first).contains("\"content\":\"hi\""));

        notify.notify_one();
        let second = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&second).contains("[DONE]"));
    }

    fn target(addr: std::net::SocketAddr) -> RouteTarget {
        RouteTarget {
            node_id: crate::identity::NodeId::from_bytes([1u8; 32]),
            inference_addr: format!("http://{addr}"),
            api_addr: addr,
            backup_inference_addrs: Vec::new(),
            backup_api_addrs: Vec::new(),
            selected_endpoint: Some(addr),
            model: "embed".into(),
            mode: crate::data::routing::RoutingMode::ModelAffinity,
            score: 1.0,
            reason: "test".into(),
            via_gateway: false,
            affinity_hit: false,
            warm: true,
            link_penalty: None,
            prefix_cache_hit: false,
        }
    }
}
