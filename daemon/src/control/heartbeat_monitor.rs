//! Heartbeat monitor: periodically probes trusted/paired peers over their
//! signed node-to-node API to track connection health bidirectionally.
//!
//! Discovery beacons tell us a peer exists; the heartbeat monitor tells us
//! whether it is actually reachable right now. Connection state
//! (`Connected`/`Disconnected`/`Unavailable`) is exposed through
//! `SwarmControl::connection_state` and serialized into `/api/nodes`.

use crate::control::swarm_broker::{BrokerError, NodeClient};
use crate::control::{ConnectionState, SwarmControl};
use crate::identity::NodeId;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, warn};

/// How many consecutive heartbeat failures before a peer becomes `Unavailable`.
const UNAVAILABLE_AFTER_FAILURES: u32 = 3;

/// Configuration for the heartbeat monitor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatConfig {
    pub interval_secs: u64,
    pub timeout_ms: u64,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            interval_secs: 15,
            timeout_ms: 3000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeResult {
    Ok,
    Rejected,
    Failed,
}

/// Background task that probes every trusted/paired peer on each tick.
pub struct HeartbeatMonitor {
    swarm: Arc<SwarmControl>,
    node_client: Arc<NodeClient>,
    config: HeartbeatConfig,
}

impl HeartbeatMonitor {
    pub fn new(swarm: Arc<SwarmControl>, node_client: Arc<NodeClient>, config: HeartbeatConfig) -> Self {
        Self { swarm, node_client, config }
    }

    async fn probe_peer(&self, peer: &crate::control::NodeInfo) -> ProbeResult {
        probe_peer(self.swarm.as_ref(), self.node_client.as_ref(), peer).await
    }

    pub async fn tick(&self) {
        let peers: Vec<crate::control::NodeInfo> = self
            .swarm
            .all_nodes()
            .into_iter()
            .filter(|n| {
                n.node_id != self.swarm.identity()
                    && n.api_port != 0
                    && !n.suspended
                    && n.trust != crate::identity::TrustState::Revoked
            })
            .collect();

        for peer in peers {
            let _ = self.probe_peer(&peer).await;
        }
    }

    pub async fn run(self: Arc<Self>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        let interval = Duration::from_secs(self.config.interval_secs.max(5));
        let mut tick_timer = tokio::time::interval(interval);
        tick_timer.tick().await;
        loop {
            tokio::select! {
                biased;
                result = shutdown.changed() => {
                    if result.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                _ = tick_timer.tick() => self.tick().await,
            }
        }
    }
}

/// One reachability check, shared by the heartbeat loop and the operator reconnect controls.
pub(crate) async fn probe_peer(
    swarm: &SwarmControl,
    client: &NodeClient,
    peer: &crate::control::NodeInfo,
) -> ProbeResult {
    if peer.suspended || peer.api_port == 0 {
        return ProbeResult::Failed;
    }
    let addr = SocketAddr::new(peer.address, peer.api_port);
    if SwarmControl::is_routable_trust(peer.trust) {
        match client.status(addr).await {
            Ok(status) if status.node_id == peer.node_id.to_hex() => {
                swarm.apply_remote_status(peer.node_id, &status);
                mark_up(swarm, peer.node_id);
                swarm.note_reciprocal_trust(peer.node_id, true);
                debug!(node = %peer.node_id, "heartbeat ok");
                ProbeResult::Ok
            }
            Ok(_) => {
                mark_rejected(swarm, peer.node_id, "status node id did not match this peer");
                ProbeResult::Rejected
            }
            Err(BrokerError::Rejected(message)) => {
                swarm.note_reciprocal_trust(peer.node_id, false);
                mark_rejected(swarm, peer.node_id, &message);
                ProbeResult::Rejected
            }
            Err(error) => {
                mark_down(swarm, peer.node_id, &error.to_string());
                ProbeResult::Failed
            }
        }
    } else {
        match client.identity_beacon(addr).await {
            Ok(beacon) if beacon.verify() && beacon.node_id == peer.node_id.to_hex() => {
                mark_up(swarm, peer.node_id);
                debug!(node = %peer.node_id, "identity probe ok");
                ProbeResult::Ok
            }
            Ok(_) => {
                mark_rejected(swarm, peer.node_id, "identity beacon did not match this peer");
                ProbeResult::Rejected
            }
            Err(error) => {
                mark_down(swarm, peer.node_id, &error.to_string());
                ProbeResult::Failed
            }
        }
    }
}

fn mark_up(swarm: &SwarmControl, node_id: NodeId) {
    swarm.heartbeat(node_id);
    swarm.record_recovery(node_id);
    swarm.set_connection_state(node_id, ConnectionState::Connected);
}

fn mark_rejected(swarm: &SwarmControl, node_id: NodeId, message: &str) {
    debug!(node = %node_id, "peer refused the probe");
    swarm.set_last_error(node_id, message);
    swarm.set_connection_state(node_id, ConnectionState::Disconnected);
}

fn mark_down(swarm: &SwarmControl, node_id: NodeId, message: &str) {
    swarm.record_failure(node_id);
    swarm.set_last_error(node_id, message);
    let fails = swarm.node_info(&node_id).map(|n| n.consecutive_failures).unwrap_or(UNAVAILABLE_AFTER_FAILURES);
    let state = if fails >= UNAVAILABLE_AFTER_FAILURES {
        ConnectionState::Unavailable
    } else {
        ConnectionState::Disconnected
    };
    swarm.set_connection_state(node_id, state);
    warn!(node = %node_id, failures = fails, "heartbeat failed");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::scheduler::SchedulingEngine;
    use crate::control::vram_broker::VramBroker;
    use crate::control::SwarmControl;
    use crate::identity::NodeId;
    use crate::registry::ModelRegistry;
    use crate::store::Store;
    use std::net::Ipv4Addr;
    use std::sync::Arc;
    use tempfile::TempDir;

    fn test_swarm() -> (Arc<SwarmControl>, Arc<Store>) {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("t.db")).unwrap());
        std::mem::forget(dir);
        let scheduler = Arc::new(SchedulingEngine::new());
        let swarm = Arc::new(SwarmControl::new(
            crate::config::Config::default(),
            NodeId::from_bytes([1u8; 32]),
            Arc::clone(&scheduler),
            Arc::new(VramBroker::new(Default::default())),
            Arc::clone(&store),
            Arc::new(std::sync::RwLock::new(ModelRegistry::new())),
        ));
        swarm.register_self("self".into(), "linux".into(), "x86_64".into(), 8080);
        (swarm, store)
    }

    #[test]
    fn heartbeat_config_defaults() {
        let cfg = HeartbeatConfig::default();
        assert_eq!(cfg.interval_secs, 15);
        assert_eq!(cfg.timeout_ms, 3000);
    }

    #[tokio::test]
    async fn tick_with_no_peers_completes() {
        let (swarm, _store) = test_swarm();
        let client = Arc::new(crate::control::swarm_broker::NodeClient::new(
            ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng),
            swarm.identity(),
            "deadbeef".repeat(16),
            Duration::from_secs(5),
        ));
        let monitor = HeartbeatMonitor::new(
            Arc::clone(&swarm),
            client,
            HeartbeatConfig { interval_secs: 1, timeout_ms: 1000 },
        );
        // No other peers, so the tick has nothing to probe. This node stays connected.
        monitor.tick().await;
        assert_eq!(swarm.connection_state(&swarm.identity()), Some(ConnectionState::Connected));
    }

    #[tokio::test]
    async fn trusted_peer_starts_connecting() {
        let (swarm, _store) = test_swarm();
        let id = NodeId::from_bytes([2u8; 32]);
        swarm.handle_discovery_event(crate::discovery::DiscoveryEvent::PeerDiscovered(
            crate::discovery::PeerInfo {
                node_id: id,
                name: "peer".into(),
                address: "10.0.0.2".parse::<Ipv4Addr>().unwrap().into(),
                api_port: 8080,
                models: vec![],
                gpu_vendor: None,
                vram_total_bytes: None,
                vram_used_bytes: None,
                rpc_port: 0,
                inference_port: 1234,
                sig: "sig".into(),
                last_seen: std::time::Instant::now(),
            },
        ));
        assert_eq!(
            swarm.connection_state(&id),
            Some(ConnectionState::Connecting)
        );
    }
}
