//! Swarm-wide broker: the gateway-side half of model lifecycle management.
//!
//! Before a request is proxied to a node, the gateway asks that node (over
//! its signed node-to-node API) to make sure the requested model is loaded.
//! The node runs its own `VramBroker` locally, so eviction and VRAM checks
//! happen where LM Studio actually is. This module is the HTTP client for
//! those calls, plus a per-node lock so concurrent requests for the same node
//! do not trigger parallel load storms.

use crate::auth::NodeRequestAuth;
use crate::discovery::Beacon;
use crate::identity::NodeId;
use axum::http::Method;
use ed25519_dalek::SigningKey;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{info, warn};

const CALL_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const TCP_KEEPALIVE: Duration = Duration::from_secs(15);

/// Classified peer probe failure suitable for displaying in operator UI without raw HTTP client internals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerProbeError {
    pub category: &'static str,
    pub status: u16,
    pub message: String,
}

fn error_chain_has_io_kind(err: &(dyn std::error::Error + 'static), kind: std::io::ErrorKind) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(io_err) = e.downcast_ref::<std::io::Error>()
            && io_err.kind() == kind
        {
            return true;
        }
        cur = e.source();
    }
    false
}

/// Classify a transport/connect error into a concise operator-facing category and message.
pub fn classify_connect_error(target: &str, err: &reqwest::Error) -> PeerProbeError {
    let lower = err.to_string().to_ascii_lowercase();
    if err.is_timeout()
        || error_chain_has_io_kind(err, std::io::ErrorKind::TimedOut)
        || lower.contains("timed out")
    {
        return PeerProbeError {
            category: "connection_timed_out",
            status: 504,
            message: format!(
                "Connection timed out reaching {target} — check firewall rules for port 8080, subnet/VLAN routing, or VPN route conflicts."
            ),
        };
    }
    if error_chain_has_io_kind(err, std::io::ErrorKind::ConnectionRefused)
        || (err.is_connect() && lower.contains("connection refused"))
        || lower.contains("connection refused")
    {
        return PeerProbeError {
            category: "connection_refused",
            status: 502,
            message: format!(
                "Connection refused by {target} — the lm-swarm daemon may not be running on that peer or is bound to 127.0.0.1 instead of 0.0.0.0."
            ),
        };
    }
    PeerProbeError {
        category: "unreachable",
        status: 502,
        message: format!(
            "Could not reach {target} — verify the host is online, on an allowed LAN/Tailscale network, and listening on the configured port."
        ),
    }
}

/// Classify a non-200 HTTP response returned during peer identity probing.
pub fn classify_http_status(target: &str, status: u16) -> PeerProbeError {
    if status == 401 || status == 403 {
        return PeerProbeError {
            category: "auth_mismatch",
            status,
            message: format!(
                "Authentication rejected by {target} (HTTP {status}) — verify gateway/admin key or peer pairing/trust settings."
            ),
        };
    }
    PeerProbeError {
        category: "unreachable",
        status: 502,
        message: format!(
            "Peer {target} returned unexpected HTTP {status} on /api/node/identity — verify the target port is an lm-swarm daemon."
        ),
    }
}

/// A node's lifecycle state as reported by `GET /api/node/status`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodeStatus {
    pub node_id: String,
    /// Identifiers currently loaded, each with its in-flight request count.
    pub models_loaded: Vec<LoadedModel>,
    pub vram_total_bytes: u64,
    pub vram_available_bytes: u64,
    /// Fields below are omitted by older peers. Missing values stay empty.
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub cpu_cores: Option<u32>,
    #[serde(default)]
    pub cpu_utilization_percent: Option<f32>,
    #[serde(default)]
    pub ram_total_bytes: Option<u64>,
    #[serde(default)]
    pub ram_available_bytes: Option<u64>,
    #[serde(default)]
    pub gpus: Vec<crate::hardware::traits::GpuInfo>,
    #[serde(default)]
    pub models: Vec<RemoteModel>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub draining: bool,
    #[serde(default)]
    pub lock_loaded_model: bool,
    #[serde(default)]
    pub pinned_models: Vec<String>,
    #[serde(default)]
    pub tailscale_ip: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub mcp_tools: Vec<crate::mcp::distributed::AdvertisedMcpTool>,
    /// Runtime coordinator mode. Older peers omit it, which reads as `false`.
    #[serde(default)]
    pub is_coordinator: bool,
    /// Real inference-server state: `online`, `offline`, or `unknown` on older peers.
    #[serde(default)]
    pub backend_status: String,
}

/// One model the peer actually has. Size is omitted when the peer does not know it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemoteModel {
    pub identifier: String,
    #[serde(default)]
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LoadedModel {
    pub identifier: String,
    pub active_requests: u32,
}

/// Why the gateway could not get a model ready on a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerError {
    /// The node could not be reached or answered with a protocol error.
    Unavailable(String),
    /// The node refused: it does not trust us, or the request was malformed.
    Rejected(String),
    /// A resident model is busy and cannot be evicted right now.
    Busy(String),
    /// The load or unload did not finish in time.
    TimedOut(String),
    /// The node declined for a VRAM reason (does not fit, unknown size).
    Vram(String),
}

impl std::fmt::Display for BrokerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BrokerError::Unavailable(m) => write!(f, "node unavailable: {m}"),
            BrokerError::Rejected(m) => write!(f, "node rejected the request: {m}"),
            BrokerError::Busy(m) => write!(f, "node busy: {m}"),
            BrokerError::TimedOut(m) => write!(f, "node timed out: {m}"),
            BrokerError::Vram(m) => write!(f, "node cannot fit the model: {m}"),
        }
    }
}

impl std::error::Error for BrokerError {}

/// HTTP status codes the node API uses for refusals.
pub mod node_status {
    pub const BUSY: u16 = 409;
    pub const VRAM: u16 = 507;
    pub const TIMEOUT: u16 = 504;
}

pub struct NodeClient {
    client: Client,
    /// Lifecycle calls may legitimately take minutes (loading a large model).
    lifecycle_client: Client,
    signing_key: SigningKey,
    node_id: NodeId,
    pub_key_hex: String,
    /// One in-flight lifecycle operation per node.
    lifecycle_locks: Mutex<HashMap<NodeId, Arc<tokio::sync::Mutex<()>>>>,
}

impl NodeClient {
    pub fn new(
        signing_key: SigningKey,
        node_id: NodeId,
        pub_key_hex: String,
        load_timeout: Duration,
    ) -> Self {
        Self {
            client: Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .tcp_keepalive(TCP_KEEPALIVE)
                .timeout(CALL_TIMEOUT)
                .build()
                .expect("building node client"),
            lifecycle_client: Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .tcp_keepalive(TCP_KEEPALIVE)
                .timeout(load_timeout + Duration::from_secs(15))
                .build()
                .expect("building node lifecycle client"),
            signing_key,
            node_id,
            pub_key_hex,
            lifecycle_locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn sign_headers(
        &self,
        method: &str,
        path: &str,
        bytes: &[u8],
    ) -> Result<axum::http::HeaderMap, BrokerError> {
        NodeRequestAuth::headers_for(
            &self.signing_key,
            self.node_id,
            &self.pub_key_hex,
            method,
            path,
            bytes,
        )
        .map_err(|e| BrokerError::Unavailable(format!("signing request: {e}")))
    }

    /// Signed request whose signature covers `path` only. `query` is appended to the URL.
    pub async fn exchange_bytes(
        &self,
        addr: SocketAddr,
        method: Method,
        path: &str,
        query: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<u8>), BrokerError> {
        let url = if query.is_empty() {
            format!("http://{addr}{path}")
        } else {
            format!("http://{addr}{path}?{query}")
        };
        let headers = self.sign_headers(method.as_str(), path, body)?;
        let mut request = self.client.request(method, &url).headers(headers);
        if !body.is_empty() {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_vec());
        }
        let response = request
            .send()
            .await
            .map_err(|e| BrokerError::Unavailable(format!("{url}: {e}")))?;
        let status = response.status().as_u16();
        let bytes = response.bytes().await.unwrap_or_default().to_vec();
        Ok((status, bytes))
    }

    pub async fn post_signed_json(
        &self,
        addr: SocketAddr,
        path: &str,
        body: &serde_json::Value,
        timeout: Duration,
    ) -> Result<(u16, serde_json::Value), BrokerError> {
        let url = format!("http://{addr}{path}");
        let bytes = serde_json::to_vec(body)
            .map_err(|e| BrokerError::Unavailable(format!("serialize body: {e}")))?;
        let headers = self.sign_headers("POST", path, &bytes)?;
        let response = self
            .client
            .post(&url)
            .timeout(timeout)
            .headers(headers)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(bytes)
            .send()
            .await
            .map_err(|e| BrokerError::Unavailable(format!("{url}: {e}")))?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let parsed = serde_json::from_str(&text)
            .unwrap_or_else(|_| serde_json::json!({ "raw": text }));
        Ok((status, parsed))
    }

    fn lifecycle_lock(&self, node: NodeId) -> Arc<tokio::sync::Mutex<()>> {
        self.lifecycle_locks
            .lock()
            .unwrap()
            .entry(node)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn call(
        &self,
        addr: SocketAddr,
        method: Method,
        path: &str,
        body: Option<&serde_json::Value>,
        slow: bool,
    ) -> Result<(u16, serde_json::Value), BrokerError> {
        let url = format!("http://{addr}{path}");
        let bytes = body.map_or_else(Vec::new, |b| b.to_string().into_bytes());
        let client = if slow { &self.lifecycle_client } else { &self.client };
        let mut request = client.request(method.clone(), &url);
        let headers = NodeRequestAuth::headers_for(
            &self.signing_key,
            self.node_id,
            &self.pub_key_hex,
            method.as_str(),
            path,
            &bytes,
        )
        .map_err(|e| BrokerError::Unavailable(format!("signing request: {e}")))?;
        request = request.headers(headers);
        if body.is_some() {
            request = request.header(reqwest::header::CONTENT_TYPE, "application/json");
        }
        let response = request
            .body(bytes)
            .send()
            .await
            .map_err(|e| BrokerError::Unavailable(format!("{url}: {e}")))?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let value = serde_json::from_str(&text).unwrap_or(serde_json::json!({ "raw": text }));
        Ok((status, value))
    }

    /// Whether `addr` trusts us. A 401 or 403 means it does not.
    pub async fn trusts_us(&self, addr: SocketAddr) -> Result<bool, BrokerError> {
        let (status, value) = self.call(addr, Method::GET, "/api/node/trust", None, false).await?;
        if status == 200 {
            return Ok(value.get("trusts_caller").and_then(|v| v.as_bool()).unwrap_or(false));
        }
        if status == 401 || status == 403 {
            return Ok(false);
        }
        Err(self.error_from(status, &value))
    }

    /// Fetch a node's lifecycle status.
    pub async fn status(&self, addr: SocketAddr) -> Result<NodeStatus, BrokerError> {
        let (status, value) = self.call(addr, Method::GET, "/api/node/status", None, false).await?;
        if status != 200 {
            return Err(self.error_from(status, &value));
        }
        serde_json::from_value(value).map_err(|e| BrokerError::Unavailable(format!("bad status payload: {e}")))
    }

    /// Fetch a peer's signed beacon. The endpoint is unauthenticated, like a UDP beacon.
    pub async fn identity_beacon(&self, addr: SocketAddr) -> Result<Beacon, BrokerError> {
        let url = format!("http://{addr}/api/node/identity");
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| BrokerError::Unavailable(format!("{url}: {e}")))?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        if status != 200 {
            return Err(self.error_from(status, &serde_json::json!({ "raw": text })));
        }
        Beacon::from_bytes(text.as_bytes()).map_err(|e| BrokerError::Unavailable(format!("bad identity payload: {e}")))
    }

    /// Fetch a peer's signed beacon and classify any failure for operator-facing UI errors.
    pub async fn fetch_identity_classified(
        &self,
        addr: SocketAddr,
        display_target: &str,
    ) -> Result<Beacon, PeerProbeError> {
        let url = format!("http://{addr}/api/node/identity");
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| classify_connect_error(display_target, &e))?;
        let status = response.status().as_u16();
        let text = response.text().await.map_err(|e| classify_connect_error(display_target, &e))?;
        if status != 200 {
            return Err(classify_http_status(display_target, status));
        }
        Beacon::from_bytes(text.as_bytes()).map_err(|_| PeerProbeError {
            category: "invalid_response",
            status: 502,
            message: format!(
                "Peer {display_target} returned an invalid /api/node/identity payload — verify it is running lm-swarm."
            ),
        })
    }

    /// Fetch a peer's beacon as JSON. Callers that admit the peer must verify the signature.
    pub async fn identity(&self, addr: SocketAddr) -> Result<serde_json::Value, BrokerError> {
        let beacon = self.identity_beacon(addr).await?;
        serde_json::to_value(beacon).map_err(|e| BrokerError::Unavailable(format!("bad identity payload: {e}")))
    }

    /// Ask `node` at `addr` to load `model`, evicting idle residents if it
    /// must. Returns once the model is loaded and verified on that node.
    pub async fn ensure_loaded(
        &self,
        node: NodeId,
        addr: SocketAddr,
        model: &str,
    ) -> Result<(), BrokerError> {
        let lock = self.lifecycle_lock(node);
        let _lock = lock.lock().await;

        // Another request may have loaded it while we waited for the lock.
        match self.status(addr).await {
            Ok(status) if status.models_loaded.iter().any(|m| m.identifier == model) => return Ok(()),
            Ok(_) => {}
            Err(e @ (BrokerError::Busy(_) | BrokerError::Vram(_))) => return Err(e),
            Err(e) => warn!(node = %node, error = %e, "could not read node status before load"),
        }

        let body = serde_json::json!({ "model": model });
        let (status, value) = self
            .call(addr, Method::POST, "/api/node/models/load", Some(&body), true)
            .await?;
        if status == 200 {
            info!(node = %node, model, "model ready on node");
            return Ok(());
        }
        Err(self.error_from(status, &value))
    }

    /// Ask `node` at `addr` to unload `model`.
    pub async fn unload(&self, node: NodeId, addr: SocketAddr, model: &str) -> Result<(), BrokerError> {
        let lock = self.lifecycle_lock(node);
        let _lock = lock.lock().await;
        let body = serde_json::json!({ "model": model });
        let (status, value) = self
            .call(addr, Method::POST, "/api/node/models/unload", Some(&body), true)
            .await?;
        if status == 200 {
            return Ok(());
        }
        Err(self.error_from(status, &value))
    }

    fn error_from(&self, status: u16, value: &serde_json::Value) -> BrokerError {
        let message = value
            .pointer("/error/message")
            .and_then(|m| m.as_str())
            .unwrap_or("no detail")
            .to_string();
        match status {
            node_status::BUSY => BrokerError::Busy(message),
            node_status::VRAM => BrokerError::Vram(message),
            node_status::TIMEOUT => BrokerError::TimedOut(message),
            401 | 403 => BrokerError::Rejected(format!("{message} (is this node trusted by the target?)")),
            400..=499 => BrokerError::Rejected(message),
            _ => BrokerError::Unavailable(format!("HTTP {status}: {message}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn classify_http_status_handles_auth_and_unexpected_codes() {
        let e401 = classify_http_status("peer.local:8080", 401);
        assert_eq!(e401.category, "auth_mismatch");
        assert_eq!(e401.status, 401);
        assert!(e401.message.contains("Authentication rejected"));

        let e403 = classify_http_status("peer.local:8080", 403);
        assert_eq!(e403.category, "auth_mismatch");
        assert_eq!(e403.status, 403);

        let e500 = classify_http_status("peer.local:8080", 500);
        assert_eq!(e500.category, "unreachable");
        assert_eq!(e500.status, 502);
        assert!(e500.message.contains("unexpected HTTP 500"));
    }

    #[tokio::test]
    async fn fetch_identity_classified_reports_connection_refused_without_raw_reqwest() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);

        let client = NodeClient::new(
            SigningKey::from_bytes(&[2u8; 32]),
            NodeId::from_bytes([1u8; 32]),
            hex::encode([3u8; 32]),
            Duration::from_secs(2),
        );
        let err = client
            .fetch_identity_classified(closed_addr, "127.0.0.1:8080")
            .await
            .unwrap_err();
        assert_eq!(err.category, "connection_refused");
        assert_eq!(err.status, 502);
        assert!(err.message.contains("127.0.0.1"));
        assert!(!err.message.contains("error sending request for url"));
    }

    #[tokio::test]
    async fn fetch_identity_classified_reports_auth_mismatch_on_401() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });

        let client = NodeClient::new(
            SigningKey::from_bytes(&[2u8; 32]),
            NodeId::from_bytes([1u8; 32]),
            hex::encode([3u8; 32]),
            Duration::from_secs(2),
        );
        let err = client
            .fetch_identity_classified(addr, "peer-a:8080")
            .await
            .unwrap_err();
        assert_eq!(err.category, "auth_mismatch");
        assert_eq!(err.status, 401);
        assert!(err.message.contains("Authentication rejected"));
        let _ = srv.await;
    }
}
