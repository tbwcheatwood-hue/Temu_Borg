//! Control plane: swarm registration, heartbeats, trust, and node health.

use crate::config::Config;
use crate::control::scheduler::SchedulingEngine;
use crate::control::vram_broker::VramBroker;
use crate::discovery::{DiscoveryEvent, PeerInfo};
use crate::hardware::traits::HardwareSnapshot;
use crate::identity::{NodeId, TrustState};
use crate::link::traits::LinkProbeResult;
use crate::registry::ModelRegistry;
use crate::store::Store;
use crate::telemetry::stream::TelemetryService;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::{Duration, Instant};
use tracing;

/// Snapshot of a known peer's operational state.
#[derive(Debug, Clone)]
pub struct NodeInfo {
    pub node_id: NodeId,
    pub name: String,
    pub listen_addr: SocketAddr,
    pub os: String,
    pub arch: String,
    pub trust: TrustState,
    pub online: bool,
    pub last_seen: Instant,
    pub last_heartbeat: Instant,
    pub hardware: Option<HardwareSnapshot>,
    pub link: Option<LinkProbeResult>,
    pub roles: Vec<String>,
    pub health_score: f32,
    pub consecutive_failures: u32,
    pub quarantined_until: Option<Instant>,
}

impl NodeInfo {
    pub fn is_healthy(&self) -> bool {
        self.online
            && self.consecutive_failures < 3
            && self.quarantined_until.map_or(true, |q| Instant::now() >= q)
            && self.health_score > 0.2
    }

    pub fn is_quarantined(&self) -> bool {
        self.quarantined_until.map_or(false, |q| Instant::now() < q)
    }
}

/// Control plane: tracks swarm membership, health, trust, and delegates
/// scheduling, VRAM, and telemetry to collaborating engines.
pub struct SwarmControl {
    config: Config,
    identity: NodeId,
    nodes: RwLock<HashMap<NodeId, NodeInfo>>,
    scheduler: Arc<SchedulingEngine>,
    vram_broker: Arc<VramBroker>,
    store: Arc<Store>,
    registry: Arc<RwLock<ModelRegistry>>,
    telemetry: Arc<TelemetryService>,
}

impl SwarmControl {
    pub fn new(
        config: Config,
        identity: NodeId,
        scheduler: Arc<SchedulingEngine>,
        vram_broker: Arc<VramBroker>,
        store: Arc<Store>,
        registry: Arc<RwLock<ModelRegistry>>,
        telemetry: Arc<TelemetryService>,
    ) -> Self {
        Self {
            config,
            identity,
            nodes: RwLock::new(HashMap::new()),
            scheduler,
            vram_broker,
            store,
            registry,
            telemetry,
        }
    }

    pub fn identity(&self) -> NodeId {
        self.identity
    }

    pub fn register_self(&self, name: String, os: String, arch: String, listen_addr: SocketAddr) {
        let mut nodes = self.nodes.write().unwrap();
        nodes.insert(
            self.identity,
            NodeInfo {
                node_id: self.identity,
                name: name.clone(),
                listen_addr,
                os: os.clone(),
                arch: arch.clone(),
                trust: TrustState::Trusted,
                online: true,
                last_seen: Instant::now(),
                last_heartbeat: Instant::now(),
                hardware: None,
                link: None,
                roles: Vec::new(),
                health_score: 1.0,
                consecutive_failures: 0,
                quarantined_until: None,
            },
        );
        let _ = self.store.upsert_node(&self.identity, &name, &os, &arch, TrustState::Trusted);
    }

    pub fn handle_discovery_event(&self, event: DiscoveryEvent) {
        match event {
            DiscoveryEvent::PeerDiscovered(peer) => {
                let mut nodes = self.nodes.write().unwrap();
                let existing = nodes.get(&peer.node_id).cloned();
                nodes.insert(
                    peer.node_id,
                    NodeInfo {
                        node_id: peer.node_id,
                        name: peer.name,
                        listen_addr: peer.listen_addr,
                        os: "unknown".into(),
                        arch: "unknown".into(),
                        trust: if self.config.auth.require_pairing {
                            TrustState::Unknown
                        } else {
                            TrustState::Trusted
                        },
                        online: true,
                        last_seen: Instant::now(),
                        last_heartbeat: Instant::now(),
                        hardware: None,
                        link: None,
                        roles: Vec::new(),
                        health_score: 0.5,
                        consecutive_failures: 0,
                        quarantined_until: None,
                    },
                );
                drop(nodes);
                if existing.is_none() {
                    tracing::info!(peer = %peer.node_id, addr = %peer.listen_addr, "peer discovered");
                }
            }
            DiscoveryEvent::PeerLost(node_id) => {
                let mut nodes = self.nodes.write().unwrap();
                if let Some(n) = nodes.get_mut(&node_id) {
                    n.online = false;
                    tracing::warn!(node = %node_id, "peer marked offline (discovery timeout)");
                }
                let _ = self.store.set_node_offline(&node_id);
            }
        }
    }

    pub fn heartbeat(&self, node_id: NodeId) {
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            n.online = true;
            n.last_seen = Instant::now();
            n.last_heartbeat = Instant::now();
            n.consecutive_failures = n.consecutive_failures.saturating_sub(1);
            n.health_score = (n.health_score + 0.1).min(1.0);
        }
        let _ = self.store.touch_node(&node_id);
    }

    pub fn update_hardware(&self, node_id: NodeId, hw: HardwareSnapshot) {
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            n.hardware = Some(hw);
        }
    }

    pub fn update_link(&self, node_id: NodeId, link: LinkProbeResult) {
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            n.link = Some(link);
        }
    }

    pub fn assign_role(&self, node_id: NodeId, role: String) {
        let _ = self.store.assign_role(&node_id, &role);
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            if !n.roles.contains(&role) {
                n.roles.push(role);
            }
        }
    }

    pub fn revoke_role(&self, node_id: NodeId, role: &str) {
        let _ = self.store.revoke_role(&node_id, role);
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            n.roles.retain(|r| r != role);
        }
    }

    pub fn set_trust(&self, node_id: NodeId, trust: TrustState) {
        let _ = self.store.set_node_trust(&node_id, trust);
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            n.trust = trust;
        }
    }

    pub fn record_failure(&self, node_id: NodeId) {
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            n.consecutive_failures += 1;
            n.health_score = (n.health_score - 0.25).max(0.0);
            if n.consecutive_failures >= 3 && n.trust != TrustState::Revoked {
                n.quarantined_until = Some(Instant::now() + Duration::from_secs(60));
                tracing::warn!(node = %node_id, "node quarantined after repeated failures");
            }
        }
    }

    pub fn record_recovery(&self, node_id: NodeId) {
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            n.consecutive_failures = 0;
            n.quarantined_until = None;
            n.health_score = (n.health_score + 0.2).min(1.0);
        }
    }

    pub fn schedulable_nodes(&self) -> Vec<NodeInfo> {
        let nodes = self.nodes.read().unwrap();
        let excluded: std::collections::HashSet<NodeId> = self
            .config
            .scheduling
            .excluded_nodes
            .iter()
            .filter_map(|s| NodeId::try_from(s.as_str()).ok())
            .collect();
        nodes
            .values()
            .filter(|n| {
                n.node_id != self.identity
                    && n.is_healthy()
                    && !excluded.contains(&n.node_id)
                    && (!self.config.auth.require_pairing || n.trust == TrustState::Trusted)
            })
            .cloned()
            .collect()
    }

    pub fn node_info(&self, node_id: &NodeId) -> Option<NodeInfo> {
        self.nodes.read().unwrap().get(node_id).cloned()
    }

    pub fn all_nodes(&self) -> Vec<NodeInfo> {
        self.nodes.read().unwrap().values().cloned().collect()
    }

    pub fn scheduler(&self) -> Arc<SchedulingEngine> {
        Arc::clone(&self.scheduler)
    }

    pub fn vram_broker(&self) -> Arc<VramBroker> {
        Arc::clone(&self.vram_broker)
    }

    pub fn store(&self) -> Arc<Store> {
        Arc::clone(&self.store)
    }

    pub fn registry(&self) -> Arc<RwLock<ModelRegistry>> {
        Arc::clone(&self.registry)
    }

    pub fn telemetry(&self) -> Arc<TelemetryService> {
        Arc::clone(&self.telemetry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};

    fn test_control() -> SwarmControl {
        let mut config = Config::default();
        config.auth.require_pairing = false;
        let identity = NodeId::from_bytes([1u8; 32]);
        let scheduler = Arc::new(SchedulingEngine::new());
        let vram_broker = Arc::new(VramBroker::new(config.vram.clone()));
        let registry = Arc::new(RwLock::new(ModelRegistry::new()));
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("t.db")).unwrap());
        let telemetry = Arc::new(TelemetryService::new());
        SwarmControl::new(
            config,
            identity,
            scheduler,
            vram_broker,
            store,
            registry,
            telemetry,
        )
    }

    #[test]
    fn register_self_and_peer_discovery() {
        let c = test_control();
        let addr: SocketAddr = "10.0.0.1:9100".parse().unwrap();
        c.register_self("self".into(), "linux".into(), "x86_64".into(), addr);
        let peer_addr: SocketAddr = "10.0.0.2:9100".parse().unwrap();
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(PeerInfo {
            node_id: NodeId::from_bytes([2u8; 32]),
            name: "peer".into(),
            listen_addr: peer_addr,
            models: vec![],
            last_seen: Instant::now(),
        }));
        let schedulable = c.schedulable_nodes();
        assert_eq!(schedulable.len(), 1);
        assert_eq!(schedulable[0].name, "peer");
    }

    #[test]
    fn failure_quarantines_node() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(PeerInfo {
            node_id: id,
            name: "p".into(),
            listen_addr: "10.0.0.2:9100".parse().unwrap(),
            models: vec![],
            last_seen: Instant::now(),
        }));
        for _ in 0..3 {
            c.record_failure(id);
        }
        assert!(c.node_info(&id).unwrap().is_quarantined());
        c.record_recovery(id);
        assert!(!c.node_info(&id).unwrap().is_quarantined());
    }

    #[test]
    fn trusted_self_is_not_schedulable_remote() {
        let c = test_control();
        assert!(c.schedulable_nodes().is_empty()); // only self registered
    }
}
