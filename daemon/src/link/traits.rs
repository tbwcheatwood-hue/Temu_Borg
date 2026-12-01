//! Link probing trait and result types.

pub use crate::hardware::traits::LinkClass;
use crate::identity::NodeId;
use std::net::SocketAddr;

/// Result of probing a peer link.
#[derive(Debug, Clone)]
pub struct LinkProbeResult {
    pub peer_node_id: NodeId,
    pub latency_ms: f32,
    pub bandwidth_mbps: f32,
    pub class: LinkClass,
    pub error: Option<String>,
    pub measured_at: i64,
}

#[async_trait::async_trait]
pub trait LinkProbe: Send + Sync + 'static {
    async fn probe(&self, peer: NodeId, addr: SocketAddr) -> LinkProbeResult;
}
