//! Swarm control-plane shared types (`PeerAvailability`, `NodeInfo`, `ConnectionState`).

use crate::hardware::traits::HardwareSnapshot;
use crate::identity::{NodeId, TrustState};
use crate::link::{LinkMetrics, LinkProbeResult, PeerEndpoint};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::time::Instant;

/// High-level swarm availability state distinguishing offline peers from
/// degraded, failed-over, temporarily unreachable, or workload-paused nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerAvailability {
    Healthy,
    Degraded,
    FailoverActive,
    TemporarilyUnreachable,
    Unavailable,
    NotAcceptingWorkloads,
    #[default]
    Unknown,
}

impl std::fmt::Display for PeerAvailability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PeerAvailability::Healthy => "healthy",
            PeerAvailability::Degraded => "degraded",
            PeerAvailability::FailoverActive => "failover_active",
            PeerAvailability::TemporarilyUnreachable => "temporarily_unreachable",
            PeerAvailability::Unavailable => "unavailable",
            PeerAvailability::NotAcceptingWorkloads => "not_accepting_workloads",
            PeerAvailability::Unknown => "unknown",
        })
    }
}

/// Snapshot of a known peer's operational state.
#[derive(Debug, Clone)]
pub struct NodeInfo {
    pub node_id: NodeId,
    pub name: String,
    /// Active primary address used for API and inference traffic.
    pub address: IpAddr,
    /// Port of the node's gateway, where the signed node API is served.
    pub api_port: u16,
    pub os: String,
    pub arch: String,
    pub trust: TrustState,
    pub online: bool,
    pub last_seen: Instant,
    pub last_heartbeat: Instant,
    pub hardware: Option<HardwareSnapshot>,
    pub link: Option<LinkProbeResult>,
    /// llama.cpp rpc-server port advertised by a verified beacon. `0` means none.
    pub rpc_port: u16,
    /// LM Studio port from the signed beacon. `0` means 1234.
    pub inference_port: u16,
    pub roles: Vec<String>,
    pub health_score: f32,
    pub consecutive_failures: u32,
    pub quarantined_until: Option<Instant>,
    /// A later beacon from another address. Recorded as a candidate until
    /// operator acceptance or authenticated verification.
    pub pending_address: Option<(IpAddr, u16, u16)>,
    /// Connection state tracked by the heartbeat monitor.
    pub connection_state: ConnectionState,
    /// Operator disconnect. Heartbeats must not mark the peer connected again.
    pub suspended: bool,
    pub hostname: String,
    pub cpu_cores: Option<u32>,
    pub last_seen_unix: i64,
    pub last_heartbeat_unix: i64,
    /// Last probe or discovery failure an operator can read. Empty when healthy.
    pub last_error: String,
    /// All known network endpoints belonging to this logical peer.
    pub endpoints: Vec<PeerEndpoint>,
    /// Currently selected endpoint `(address, api_port)`.
    pub active_endpoint: Option<SocketAddr>,
    /// Operator-pinned primary endpoint `(address, api_port)`.
    pub pinned_endpoint: Option<SocketAddr>,
    /// Timestamp of the last route switch for cooldown enforcement.
    pub last_route_switch: Option<Instant>,
    /// Granular availability state for orchestration & UI.
    pub availability: PeerAvailability,
    /// Whether this node is currently accepting new workloads.
    pub accepting_workloads: bool,
}

/// Direction-agnostic connection state for a peer, tracked by the heartbeat
/// monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ConnectionState {
    #[default]
    Unknown,
    Connecting,
    Connected,
    Disconnected,
    Unavailable,
}

impl NodeInfo {
    pub fn is_healthy(&self) -> bool {
        self.online
            && self.consecutive_failures < 3
            && self.quarantined_until.is_none_or(|q| Instant::now() >= q)
            && self.health_score > 0.2
    }

    pub fn is_quarantined(&self) -> bool {
        self.quarantined_until.is_some_and(|q| Instant::now() < q)
    }

    /// Metrics for the currently active endpoint (if tracked).
    pub fn active_link_metrics(&self) -> Option<&LinkMetrics> {
        let active = self.active_endpoint?;
        self.endpoints
            .iter()
            .find(|ep| ep.socket_addr() == active)
            .map(|ep| &ep.metrics)
    }
}
