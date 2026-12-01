//! Swarm-wide broker: the gateway-side half of model lifecycle management.
//!
//! Before a request is proxied to a node, the gateway asks that node (over
//! its signed node-to-node API) to make sure the requested model is loaded.
//! The node runs its own `VramBroker` locally, so eviction and VRAM checks
//! happen where LM Studio actually is. This module is the HTTP client for
//! those calls, plus a per-node lock so concurrent requests for the same node
//! do not trigger parallel load storms.

use crate::auth::NodeRequestAuth;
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
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A node's lifecycle state as reported by `GET /api/node/status`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodeStatus {
    pub node_id: String,
    /// Identifiers currently loaded, each with its in-flight request count.
    pub models_loaded: Vec<LoadedModel>,
    pub vram_total_bytes: u64,
    pub vram_available_bytes: u64,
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
                .timeout(CALL_TIMEOUT)
                .build()
                .expect("building node client"),
            lifecycle_client: Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(load_timeout + Duration::from_secs(15))
                .build()
                .expect("building node lifecycle client"),
            signing_key,
            node_id,
            pub_key_hex,
            lifecycle_locks: Mutex::new(HashMap::new()),
        }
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
