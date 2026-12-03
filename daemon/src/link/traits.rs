//! Link probing trait and result types.

pub use crate::hardware::traits::LinkClass;
use crate::identity::NodeId;
use crate::link::quality::LinkQualityTier;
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
    pub endpoint: Option<SocketAddr>,
    pub jitter_ms: Option<f32>,
    pub packet_loss_ratio: Option<f32>,
    pub connect_time_ms: Option<f32>,
    pub quality_score: Option<f32>,
    pub quality_tier: Option<LinkQualityTier>,
}

#[async_trait::async_trait]
pub trait LinkProbe: Send + Sync + 'static {
    async fn probe(&self, peer: NodeId, addr: SocketAddr) -> LinkProbeResult;
}
