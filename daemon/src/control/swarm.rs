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
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::RwLock;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// Snapshot of a known peer's operational state.
#[derive(Debug, Clone)]
pub struct NodeInfo {
    pub node_id: NodeId,
    pub name: String,
    /// Address this peer's beacons arrive from (never a self-reported value).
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
/// scheduling and VRAM to collaborating engines.
pub struct SwarmControl {
    config: Config,
    identity: NodeId,
    nodes: RwLock<HashMap<NodeId, NodeInfo>>,
    scheduler: Arc<SchedulingEngine>,
    vram_broker: Arc<VramBroker>,
    store: Arc<Store>,
    registry: Arc<RwLock<ModelRegistry>>,
}

impl SwarmControl {
    pub fn new(
        config: Config,
        identity: NodeId,
        scheduler: Arc<SchedulingEngine>,
        vram_broker: Arc<VramBroker>,
        store: Arc<Store>,
        registry: Arc<RwLock<ModelRegistry>>,
    ) -> Self {
        Self {
            config,
            identity,
            nodes: RwLock::new(HashMap::new()),
            scheduler,
            vram_broker,
            store,
            registry,
        }
    }

    pub fn identity(&self) -> NodeId {
        self.identity
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn register_self(&self, name: String, os: String, arch: String, api_port: u16) {
        let mut nodes = self.nodes.write().unwrap();
        nodes.insert(
            self.identity,
            NodeInfo {
                node_id: self.identity,
                name: name.clone(),
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                api_port,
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
        drop(nodes);
        if let Err(e) = self.store.upsert_node(&self.identity, &name, &os, &arch, TrustState::Trusted) {
            warn!(error = %e, "failed to persist self registration");
        }
    }

    pub fn handle_discovery_event(&self, event: DiscoveryEvent) {
        match event {
            DiscoveryEvent::PeerDiscovered(peer) => self.peer_discovered(peer),
            DiscoveryEvent::PeerLost(node_id) => {
                let mut nodes = self.nodes.write().unwrap();
                if let Some(n) = nodes.get_mut(&node_id) {
                    n.online = false;
                    warn!(node = %node_id, "peer marked offline (discovery timeout)");
                }
                drop(nodes);
                if let Err(e) = self.store.set_node_offline(&node_id) {
                    warn!(error = %e, "failed to mark peer offline in store");
                }
            }
        }
    }

    /// Record a verified, freshly signed beacon. Trust is never granted here:
    /// it comes from what an operator previously decided (persisted), else
    /// stays `Unknown` until approved.
    fn peer_discovered(&self, peer: PeerInfo) {
        let stored = self.store.node_trust(&peer.node_id).unwrap_or_else(|e| {
            warn!(error = %e, "failed to read stored trust for peer");
            None
        });
        if stored == Some(TrustState::Revoked) {
            info!(peer = %peer.node_id, "ignoring revoked peer");
            self.nodes.write().unwrap().remove(&peer.node_id);
            return;
        }
        let trust = stored.unwrap_or(TrustState::Unknown);

        let mut nodes = self.nodes.write().unwrap();
        let is_new = !nodes.contains_key(&peer.node_id);
        let hardware = nodes.get(&peer.node_id).and_then(|n| n.hardware.clone());
        nodes.insert(
            peer.node_id,
            NodeInfo {
                node_id: peer.node_id,
                name: peer.name,
                address: peer.address,
                api_port: peer.api_port,
                os: "unknown".into(),
                arch: "unknown".into(),
                trust,
                online: true,
                last_seen: Instant::now(),
                last_heartbeat: Instant::now(),
                hardware,
                link: None,
                roles: Vec::new(),
                // Unknown peers are never routed to, so their score only matters once approved.
                health_score: if is_new { 0.5 } else { 1.0 },
                consecutive_failures: 0,
                quarantined_until: None,
            },
        );
        drop(nodes);
        if is_new {
            info!(peer = %peer.node_id, addr = %peer.address, trust = ?trust, "peer discovered");
        }

        // Publish the peer's inventory so its models are routable once trusted.
        let entries = peer
            .models
            .into_iter()
            .map(|id| {
                let mut entry = crate::registry::ModelEntry::new(id.clone(), id);
                entry.host_node = Some(peer.node_id);
                entry
            })
            .collect();
        self.registry.write().unwrap().replace_node_models(peer.node_id, entries);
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
        drop(nodes);
        if let Err(e) = self.store.touch_node(&node_id) {
            warn!(error = %e, "failed to touch node in store");
        }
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
        if let Err(e) = self.store.assign_role(&node_id, &role) {
            warn!(error = %e, "failed to persist role");
        }
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            if !n.roles.contains(&role) {
                n.roles.push(role);
            }
        }
    }

    pub fn revoke_role(&self, node_id: NodeId, role: &str) {
        if let Err(e) = self.store.revoke_role(&node_id, role) {
            warn!(error = %e, "failed to persist role removal");
        }
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            n.roles.retain(|r| r != role);
        }
    }

    /// Set a peer's trust and persist it so it survives restarts.
    pub fn set_trust(&self, node_id: NodeId, trust: TrustState) {
        {
            let mut nodes = self.nodes.write().unwrap();
            match nodes.get_mut(&node_id) {
                Some(n) => n.trust = trust,
                None => {
                    // Remember revoked-but-offline peers too.
                    if trust != TrustState::Revoked {
                        warn!(node = %node_id, "cannot set trust on unknown peer");
                        return;
                    }
                    nodes.insert(
                        node_id,
                        NodeInfo {
                            node_id,
                            name: String::new(),
                            address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                            api_port: 0,
                            os: String::new(),
                            arch: String::new(),
                            trust,
                            online: false,
                            last_seen: Instant::now(),
                            last_heartbeat: Instant::now(),
                            hardware: None,
                            link: None,
                            roles: Vec::new(),
                            health_score: 0.0,
                            consecutive_failures: 0,
                            quarantined_until: None,
                        },
                    );
                }
            }
        }
        // The peer may never have been written to the store (discovery does not
        // persist peers), so upsert rather than update.
        let info = self.nodes.read().unwrap().get(&node_id).cloned();
        let (name, os, arch) = info.map_or_else(
            || (node_id.short(), String::new(), String::new()),
            |n| (n.name, n.os, n.arch),
        );
        if let Err(e) = self.store.upsert_node(&node_id, &name, &os, &arch, trust) {
            error!(error = %e, "failed to persist trust decision");
        }
        info!(node = %node_id, trust = ?trust, "peer trust updated");
    }

    pub fn record_failure(&self, node_id: NodeId) {
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            n.consecutive_failures += 1;
            n.health_score = (n.health_score - 0.25).max(0.0);
            if n.consecutive_failures >= 3 && n.trust != TrustState::Revoked {
                n.quarantined_until = Some(Instant::now() + Duration::from_secs(60));
                warn!(node = %node_id, "node quarantined after repeated failures");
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

    /// Whether a node may receive routed work: explicitly approved only.
    pub fn is_routable_trust(trust: TrustState) -> bool {
        matches!(trust, TrustState::Trusted | TrustState::Paired)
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
                    && Self::is_routable_trust(n.trust)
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

    /// True when `node_id` is on the operator's allow-list (`auth.trusted_nodes`)
    /// or has been approved through the trust API.
    pub fn is_trusted_node(&self, node_id: &NodeId) -> bool {
        self.config
            .auth
            .trusted_nodes
            .iter()
            .any(|s| NodeId::try_from(s.as_str()).map(|id| id == *node_id).unwrap_or(false))
            || self
                .node_info(node_id)
                .map(|n| Self::is_routable_trust(n.trust))
                .unwrap_or(false)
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

}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_control() -> SwarmControl {
        let mut config = Config::default();
        let identity = NodeId::from_bytes([1u8; 32]);
        let scheduler = Arc::new(SchedulingEngine::new());
        let vram_broker = Arc::new(VramBroker::new(config.vram.clone()));
        let registry = Arc::new(RwLock::new(ModelRegistry::new()));
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("t.db")).unwrap());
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

    fn peer(id: u8) -> PeerInfo {
        PeerInfo {
            node_id: NodeId::from_bytes([id; 32]),
            name: "peer".into(),
            address: "10.0.0.2".parse().unwrap(),
            api_port: 8080,
            models: vec!["llama-3.1-8b".into()],
            last_seen: Instant::now(),
        }
    }

    #[test]
    fn discovered_peer_is_not_schedulable_until_approved() {
        let c = test_control();
        c.register_self("self".into(), "linux".into(), "x86_64".into(), 8080);
        let p = peer(2);
        let id = p.node_id;
        // Discovery never implies trust, whatever the pairing settings.
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(p));
        assert!(c.schedulable_nodes().is_empty());
        // Its inventory is visible in the registry regardless.
        assert!(c.registry().read().unwrap().get("llama-3.1-8b").is_some());

        c.set_trust(id, TrustState::Trusted);
        let schedulable = c.schedulable_nodes();
        assert_eq!(schedulable[0].name, "peer");
        // A later beacon must not reset the decision.
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        assert_eq!(c.schedulable_nodes().len(), 1);
    }

    #[test]
    fn trust_decision_survives_a_new_control_instance() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        // Same store, fresh in-memory state: the beacon restores persisted trust.
        let mut config = Config::default();
        let c2 = SwarmControl::new(
            config,
            NodeId::from_bytes([1u8; 32]),
            Arc::new(SchedulingEngine::new()),
            Arc::new(VramBroker::new(Default::default())),
            Arc::clone(&c.store()),
            Arc::new(RwLock::new(ModelRegistry::new())),
        );
        c2.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        assert_eq!(c2.schedulable_nodes().len(), 1);
    }

    #[test]
    fn revoked_peer_is_dropped_and_stays_dropped() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        assert_eq!(c.schedulable_nodes().len(), 1);
        c.set_trust(id, TrustState::Revoked);
        assert!(c.schedulable_nodes().is_empty());
        // A valid-looking beacon from a revoked peer changes nothing.
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        assert!(c.node_info(&id).is_none());
        assert!(c.schedulable_nodes().is_empty());
    }

    #[test]
    fn failure_quarantines_node() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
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

    #[test]
    fn configured_trusted_nodes_are_recognised() {
        let mut config = Config::default();
        config.auth.trusted_nodes = vec![NodeId::from_bytes([7u8; 32]).to_hex()];
        let c = SwarmControl::new(
            config,
            NodeId::from_bytes([1u8; 32]),
            Arc::new(SchedulingEngine::new()),
            Arc::new(VramBroker::new(Default::default())),
            Arc::new(Store::open(&tempfile::tempdir().unwrap().path().join("t.db")).unwrap()),
            Arc::new(RwLock::new(ModelRegistry::new())),
        );
        assert!(c.is_trusted_node(&NodeId::from_bytes([7u8; 32])));
        assert!(!c.is_trusted_node(&NodeId::from_bytes([8u8; 32])));
    }
}
