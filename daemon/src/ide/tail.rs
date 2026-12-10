//! Live MCP & multi-agent pipeline execution tail stream.
//!
//! Broadcasts real-time MCP tool dispatches/results and pipeline stage events
//! over SSE (`/api/swarm/tail`) and WebSocket (`/api/swarm/tail/ws`) with a
//! bounded in-memory ring history so newly opened UI tabs immediately see recent
//! cross-node activity.

use crate::data::gateway::{GatewayState, api_error, parse_telemetry_auth};
use crate::data::orchestrate::origin_allowed;
use crate::identity::GatewayAuth;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};

const HISTORY_LIMIT: usize = 200;
const BROADCAST_CAPACITY: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SwarmTailEvent {
    pub seq: u64,
    pub timestamp_ms: i64,
    pub kind: String,
    pub source_node: String,
    pub target_node: String,
    #[serde(default)]
    pub source_node_id: Option<String>,
    #[serde(default)]
    pub target_node_id: Option<String>,
    #[serde(default)]
    pub traffic_type: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    pub tool: Option<String>,
    pub stage_id: Option<String>,
    pub run_id: Option<String>,
    pub status: String,
    pub exit_code: Option<i32>,
    pub latency_ms: Option<u64>,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub message: Option<String>,
    /// Tailnet identity of the calling peer, resolved by Tailscale `whois`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_identity: Option<String>,
    /// Auto-routing tier (`light` / `standard` / `heavy`), when one was chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// Why the winning node lost link points, e.g. `relay link,rtt 220ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_penalty: Option<String>,
    /// W3C trace id (`00-<32 hex>-<16 hex>-01`) of the request that produced this event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// Span id of the emitting stage, so the console can link event -> waterfall row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    /// True when the request hit a cross-session prefix-cache entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_cache_hit: Option<bool>,
    /// Live mean time to first SSE delta on `(node, model)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ewma_ttft_ms: Option<f64>,
    /// Live mean inter-token decode latency on `(node, model)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ewma_tpot_ms: Option<f64>,
    /// Thermal/power penalty that applied to the winning node, with its reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thermal_penalty: Option<String>,
    /// External MCP upstream that served the call, when one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
}

pub struct SwarmTailHub {
    seq: AtomicU64,
    history: Mutex<VecDeque<SwarmTailEvent>>,
    tx: broadcast::Sender<SwarmTailEvent>,
}

impl Default for SwarmTailHub {
    fn default() -> Self {
        Self::new()
    }
}

impl SwarmTailHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            seq: AtomicU64::new(1),
            history: Mutex::new(VecDeque::with_capacity(HISTORY_LIMIT)),
            tx,
        }
    }

    pub fn publish(&self, mut event: SwarmTailEvent) -> SwarmTailEvent {
        event.seq = self.seq.fetch_add(1, Ordering::Relaxed);
        if event.timestamp_ms <= 0 {
            event.timestamp_ms = chrono::Utc::now().timestamp_millis();
        }
        {
            let mut guard = self.history.lock().unwrap();
            if guard.len() >= HISTORY_LIMIT {
                guard.pop_front();
            }
            guard.push_back(event.clone());
        }
        let _ = self.tx.send(event.clone());
        event
    }

    pub fn subscribe(&self) -> (Vec<SwarmTailEvent>, broadcast::Receiver<SwarmTailEvent>) {
        let rx = self.tx.subscribe();
        let history = self.history.lock().unwrap().iter().cloned().collect();
        (history, rx)
    }
}

pub async fn tail_sse(State(state): State<GatewayState>) -> Response {
    let hub = state.mcp_router.tail_hub();
    let (history, mut rx) = hub.subscribe();
    let (tx, mpsc_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(128);

    tokio::spawn(async move {
        let mut last_seq = 0u64;
        for ev in history {
            last_seq = last_seq.max(ev.seq);
            if let Ok(line) = serde_json::to_string(&ev) {
                let chunk = format!("data: {line}\n\n");
                if tx.send(Ok(Bytes::from(chunk))).await.is_err() {
                    return;
                }
            }
        }
        let mut keepalive = tokio::time::interval(Duration::from_secs(15));
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                res = rx.recv() => {
                    match res {
                        Ok(ev) => {
                            if ev.seq <= last_seq {
                                continue;
                            }
                            last_seq = ev.seq;
                            if let Ok(line) = serde_json::to_string(&ev) {
                                let chunk = format!("data: {line}\n\n");
                                if tx.send(Ok(Bytes::from(chunk))).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = keepalive.tick() => {
                    if tx.send(Ok(Bytes::from_static(b": keepalive\n\n"))).await.is_err() {
                        return;
                    }
                }
            }
        }
    });

    let stream = futures_util::stream::unfold(mpsc_rx, |mut r| async move {
        r.recv().await.map(|item| (item, r))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(axum::body::Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub async fn tail_ws(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<GatewayState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    if !origin_allowed(origin, host) {
        return api_error(StatusCode::FORBIDDEN, "websocket origin is not local");
    }
    if q.contains_key("api_key") {
        return api_error(
            StatusCode::UNAUTHORIZED,
            "send the API key as the first websocket message",
        );
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(|s| s.trim().to_string());
    let auth = Arc::clone(&state.auth);
    let hub = state.mcp_router.tail_hub();
    ws.on_upgrade(move |socket| tail_socket(socket, hub, auth, bearer))
}

async fn tail_socket(
    mut socket: WebSocket,
    hub: Arc<SwarmTailHub>,
    auth: Arc<GatewayAuth>,
    bearer: Option<String>,
) {
    if auth.enabled {
        let header_ok = bearer
            .as_deref()
            .is_some_and(|k| auth.check_api_key(Some(k)) || auth.check_admin_key(Some(k)));
        if !header_ok {
            let key = match tokio::time::timeout(Duration::from_secs(5), socket.recv()).await {
                Ok(Some(Ok(Message::Text(text)))) => parse_telemetry_auth(&text),
                _ => None,
            };
            if !key
                .as_deref()
                .is_some_and(|k| auth.check_api_key(Some(k)) || auth.check_admin_key(Some(k)))
            {
                let _ = socket.send(Message::Close(None)).await;
                return;
            }
        }
    }

    let (history, mut rx) = hub.subscribe();
    let mut last_seq = 0u64;
    for ev in history {
        last_seq = last_seq.max(ev.seq);
        if let Ok(text) = serde_json::to_string(&ev)
            && socket.send(Message::Text(text.into())).await.is_err()
        {
            return;
        }
    }

    loop {
        tokio::select! {
            biased;
            res = rx.recv() => {
                match res {
                    Ok(ev) => {
                        if ev.seq <= last_seq {
                            continue;
                        }
                        last_seq = ev.seq;
                        if let Ok(text) = serde_json::to_string(&ev)
                            && socket.send(Message::Text(text.into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Ping(p))) => {
                        if socket.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directed_traffic_event_roundtrip_all_types() {
        let hub = SwarmTailHub::new();
        let traffic_types = [
            "inference",
            "mcp_call",
            "mcp_result",
            "pipeline_handoff",
            "critique_loop",
            "failover",
        ];

        for tt in traffic_types {
            let published = hub.publish(SwarmTailEvent {
                seq: 0,
                timestamp_ms: 0,
                kind: format!("test_{tt}"),
                source_node: "coord".into(),
                target_node: "worker".into(),
                source_node_id: Some("00".repeat(32)),
                target_node_id: Some("11".repeat(32)),
                traffic_type: Some(tt.into()),
                model: (tt == "inference" || tt == "pipeline_handoff").then(|| "qwen2.5".into()),
                tool_name: (tt == "mcp_call" || tt == "mcp_result").then(|| "read_file".into()),
                tool: (tt == "mcp_call" || tt == "mcp_result").then(|| "read_file".into()),
                stage_id: Some("coder".into()),
                run_id: Some("run-1".into()),
                status: "ok".into(),
                exit_code: Some(0),
                latency_ms: Some(42),
                stdout: None,
                stderr: None,
                message: None,
                ..Default::default()
            });
            let json = serde_json::to_string(&published).unwrap();
            let decoded: SwarmTailEvent = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded.traffic_type.as_deref(), Some(tt));
            assert_eq!(
                decoded.source_node_id.as_deref(),
                Some(&"00".repeat(32)[..])
            );
            assert_eq!(
                decoded.target_node_id.as_deref(),
                Some(&"11".repeat(32)[..])
            );
            assert_eq!(decoded.latency_ms, Some(42));
        }
    }
}
