//! Control plane: swarm registration, heartbeats, trust, and node health.

use crate::config::Config;
use crate::control::scheduler::SchedulingEngine;
use crate::control::vram_broker::VramBroker;
use crate::discovery::{DiscoveryEvent, PeerInfo};
use crate::hardware::traits::{GpuInfo, GpuVendor, HardwareSnapshot};
use crate::identity::{NodeId, TrustState};
use crate::link::traits::LinkProbeResult;
use crate::registry::ModelRegistry;
use crate::store::Store;
use crate::telemetry::{hardware_sample, TelemetryHub};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex, RwLock};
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
    /// llama.cpp rpc-server port advertised by a verified beacon. `0` means none.
    pub rpc_port: u16,
    /// LM Studio port from the signed beacon. `0` means 1234.
    pub inference_port: u16,
    pub roles: Vec<String>,
    pub health_score: f32,
    pub consecutive_failures: u32,
    pub quarantined_until: Option<Instant>,
    /// A later beacon from another address. It is not used until the operator accepts it.
    pub pending_address: Option<(IpAddr, u16, u16)>,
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
    telemetry: Arc<TelemetryHub>,
    /// Beacon signatures already accepted in this process, so a replay cannot
    /// be applied a second time. The pinned address is what survives a restart.
    seen_beacons: Mutex<HashMap<String, Instant>>,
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
        let control = Self {
            config,
            identity,
            nodes: RwLock::new(HashMap::new()),
            scheduler,
            vram_broker,
            store,
            registry,
            telemetry: Arc::new(TelemetryHub::new()),
            seen_beacons: Mutex::new(HashMap::new()),
        };
        control.restore_pins();
        control
    }

    /// Put saved trusted addresses in memory before any beacon arrives.
    fn restore_pins(&self) {
        let peers = match self.store.pinned_peers() {
            Ok(peers) => peers,
            Err(e) => {
                warn!(error = %e, "could not load pinned peer addresses");
                return;
            }
        };
        let mut nodes = self.nodes.write().unwrap();
        for peer in peers {
            nodes.entry(peer.node_id).or_insert(NodeInfo {
                node_id: peer.node_id,
                name: peer.name,
                address: peer.address,
                api_port: peer.api_port,
                os: "unknown".into(),
                arch: "unknown".into(),
                trust: peer.trust,
                online: false,
                last_seen: Instant::now(),
                last_heartbeat: Instant::now(),
                hardware: None,
                link: None,
                rpc_port: 0,
                inference_port: peer.inference_port,
                roles: Vec::new(),
                health_score: 0.5,
                consecutive_failures: 0,
                quarantined_until: None,
                pending_address: None,
            });
        }
    }

    /// True when this exact signed beacon was already handled. A repeat is a replay.
    fn remember_beacon(&self, sig: &str) -> bool {
        if sig.is_empty() {
            return false;
        }
        let mut seen = self.seen_beacons.lock().unwrap();
        let now = Instant::now();
        seen.retain(|_, seen_at| now.saturating_duration_since(*seen_at) < Duration::from_secs(120));
        if seen.contains_key(sig) {
            return true;
        }
        if seen.len() >= 4096
            && let Some(oldest) = seen.iter().min_by_key(|(_, at)| *at).map(|(sig, _)| sig.clone()) {
                seen.remove(&oldest);
            }
        seen.insert(sig.to_string(), now);
        false
    }

    pub fn telemetry(&self) -> Arc<TelemetryHub> {
        Arc::clone(&self.telemetry)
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
                rpc_port: 0,
                inference_port: self.config.node.inference_port,
                roles: Vec::new(),
                health_score: 1.0,
                consecutive_failures: 0,
                quarantined_until: None,
                pending_address: None,
            },
        );
        drop(nodes);
        if let Err(e) = self.store.upsert_node(&self.identity, &name, &os, &arch, TrustState::Trusted) {
            warn!(error = %e, "failed to persist self registration");
        }
    }

    pub fn handle_discovery_event(&self, event: DiscoveryEvent) -> Option<(NodeId, std::net::SocketAddr)> {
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
                None
            }
        }
    }

    /// Record a verified, freshly signed beacon. Trust is never granted here:
    /// it comes from what an operator previously decided (persisted), else
    /// stays `Unknown` until approved. Returns a probe target when the peer
    /// is new or its observed address changed.
    fn peer_discovered(&self, peer: PeerInfo) -> Option<(NodeId, std::net::SocketAddr)> {
        let stored = self.store.node_trust(&peer.node_id).unwrap_or_else(|e| {
            warn!(error = %e, "failed to read stored trust for peer");
            None
        });
        if stored == Some(TrustState::Revoked) {
            info!(peer = %peer.node_id, "ignoring revoked peer");
            self.nodes.write().unwrap().remove(&peer.node_id);
            return None;
        }
        // A stored Paired decision is restored, never created, by discovery.
        let trust = stored.unwrap_or(TrustState::Unknown);
        if self.remember_beacon(&peer.sig) {
            tracing::debug!(peer = %peer.node_id, "dropping a replayed beacon");
            return None;
        }

        let mut nodes = self.nodes.write().unwrap();
        let previous = nodes.get(&peer.node_id).cloned();
        let is_new = previous.is_none();
        let address_changed = previous
            .as_ref()
            .map(|n| n.address != peer.address || n.api_port != peer.api_port)
            .unwrap_or(true);
        // A trusted or paired peer keeps the address it was approved at.
        // A beacon from another source is recorded and left for the operator.
        if Self::is_routable_trust(trust)
            && let Some(prev) = previous.as_ref()
                && (prev.address != peer.address || prev.api_port != peer.api_port) {
                    if let Some(current) = nodes.get_mut(&peer.node_id) {
                        current.pending_address = Some((peer.address, peer.api_port, peer.inference_port));
                    }
                    warn!(
                        peer = %peer.node_id,
                        pinned = %prev.address,
                        observed = %peer.address,
                        "ignoring beacon that would move a trusted peer"
                    );
                    return None;
                }
        let link = if address_changed {
            None
        } else {
            previous.as_ref().and_then(|n| n.link.clone())
        };
        let hardware = beacon_hardware(previous.as_ref().and_then(|n| n.hardware.clone()), &peer);
        nodes.insert(
            peer.node_id,
            NodeInfo {
                node_id: peer.node_id,
                name: peer.name,
                address: peer.address,
                api_port: peer.api_port,
                os: previous.as_ref().map(|n| n.os.clone()).unwrap_or_else(|| "unknown".into()),
                arch: previous.as_ref().map(|n| n.arch.clone()).unwrap_or_else(|| "unknown".into()),
                trust,
                online: true,
                last_seen: Instant::now(),
                last_heartbeat: Instant::now(),
                hardware: hardware.clone(),
                link,
                rpc_port: peer.rpc_port,
                inference_port: peer.inference_port,
                roles: previous.as_ref().map(|n| n.roles.clone()).unwrap_or_default(),
                health_score: previous.as_ref().map(|n| n.health_score).unwrap_or(0.5),
                consecutive_failures: previous.as_ref().map(|n| n.consecutive_failures).unwrap_or(0),
                quarantined_until: previous.as_ref().and_then(|n| n.quarantined_until),
                pending_address: None,
            },
        );
        drop(nodes);
        if is_new {
            info!(peer = %peer.node_id, addr = %peer.address, trust = ?trust, "peer discovered");
        }
        if let Some(hw) = hardware {
            self.telemetry.publish(hardware_sample(peer.node_id, hw, None));
        }

        // Publish the peer's inventory so its models are routable once trusted.
        let entries: Vec<crate::registry::ModelEntry> = peer
            .models
            .iter()
            .map(|id| {
                let mut entry = crate::registry::ModelEntry::new(id.clone(), id.clone());
                entry.host_node = Some(peer.node_id);
                if let Some(existing) = self.registry.read().unwrap().get(id) {
                    entry.roles = existing.roles.clone();
                }
                entry
            })
            .collect();
        self.registry.write().unwrap().replace_node_models(peer.node_id, entries);

        if Self::is_routable_trust(trust) {
            self.persist_pin(peer.node_id, peer.address, peer.api_port, peer.inference_port);
        }
        address_changed.then_some((peer.node_id, std::net::SocketAddr::new(peer.address, peer.api_port)))
    }

    fn persist_pin(&self, node_id: NodeId, address: IpAddr, api_port: u16, inference_port: u16) {
        if address.is_unspecified() || api_port == 0 {
            return;
        }
        if let Err(e) = self.store.set_pinned_endpoint(&node_id, address, api_port, inference_port) {
            warn!(error = %e, "failed to persist pinned peer address");
        }
    }

    /// Apply the address recorded from a beacon that did not match the pin.
    pub fn accept_pending_address(&self, node_id: NodeId) -> bool {
        let accepted = {
            let mut nodes = self.nodes.write().unwrap();
            let Some(node) = nodes.get_mut(&node_id) else {
                return false;
            };
            let Some((address, api_port, inference_port)) = node.pending_address.take() else {
                return false;
            };
            node.address = address;
            node.api_port = api_port;
            node.inference_port = inference_port;
            node.link = None;
            (address, api_port, inference_port)
        };
        self.persist_pin(node_id, accepted.0, accepted.1, accepted.2);
        true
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
        let link = {
            let mut nodes = self.nodes.write().unwrap();
            let Some(n) = nodes.get_mut(&node_id) else {
                return;
            };
            n.hardware = Some(hw.clone());
            n.link.clone()
        };
        self.telemetry.publish(hardware_sample(node_id, hw, link.as_ref()));
    }

    pub fn update_link(&self, node_id: NodeId, link: LinkProbeResult) {
        let hardware = {
            let mut nodes = self.nodes.write().unwrap();
            let Some(n) = nodes.get_mut(&node_id) else {
                return;
            };
            n.link = Some(link.clone());
            n.hardware.clone()
        };
        if let Some(hw) = hardware {
            self.telemetry.publish(hardware_sample(node_id, hw, Some(&link)));
        }
    }

    /// Move between Trusted and Paired from a signed answer. Revoked is left
    /// alone, and this is never called from discovery.
    pub fn note_reciprocal_trust(&self, node_id: NodeId, they_trust_us: bool) {
        let current = self.node_info(&node_id).map(|n| n.trust);
        match (current, they_trust_us) {
            (Some(TrustState::Revoked), _) | (None, _) => {}
            (Some(TrustState::Trusted), true) => self.set_trust(node_id, TrustState::Paired),
            (Some(TrustState::Paired), false) => self.set_trust(node_id, TrustState::Trusted),
            _ => {}
        }
    }

    pub fn assign_role(&self, node_id: NodeId, role: String) {
        if let Err(e) = self.store.assign_role(&node_id, &role) {
            warn!(error = %e, "failed to persist role");
        }
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id)
            && !n.roles.contains(&role) {
                n.roles.push(role);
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
                            rpc_port: 0,
                            inference_port: 0,
                            roles: Vec::new(),
                            health_score: 0.0,
                            consecutive_failures: 0,
                            quarantined_until: None,
                            pending_address: None,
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
        if Self::is_routable_trust(trust) {
            if let Some(node) = self.node_info(&node_id) {
                self.persist_pin(node_id, node.address, node.api_port, node.inference_port);
            }
        } else if let Err(e) = self.store.clear_pinned_endpoint(&node_id) {
            warn!(error = %e, "failed to clear pinned peer address");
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

    /// Switch the live profile and remember it so the next start keeps it.
    pub fn set_scheduling_profile(&self, profile: crate::config::SchedulingProfile) -> Result<(), String> {
        self.scheduler.set_profile(profile);
        self.store
            .set_scheduling_profile(profile)
            .map_err(|e| format!("could not save the scheduling profile: {e}"))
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

/// Copy only the VRAM and vendor fields a beacon actually carries.
/// Utilization and temperature stay unset.
fn beacon_hardware(previous: Option<HardwareSnapshot>, peer: &PeerInfo) -> Option<HardwareSnapshot> {
    if peer.gpu_vendor.is_none() && peer.vram_total_bytes.is_none() && peer.vram_used_bytes.is_none() {
        return previous;
    }
    let mut hw = previous.unwrap_or_default();
    if hw.gpus.is_empty() {
        hw.gpus.push(GpuInfo::default());
    }
    let gpu = &mut hw.gpus[0];
    if let Some(vendor) = peer.gpu_vendor.as_deref() {
        gpu.vendor = match vendor.to_lowercase().as_str() {
            "nvidia" => GpuVendor::Nvidia,
            "amd" => GpuVendor::Amd,
            "intel" => GpuVendor::Intel,
            "apple" => GpuVendor::Apple,
            _ => GpuVendor::Unknown,
        };
    }
    if let Some(total) = peer.vram_total_bytes {
        gpu.vram_total_bytes = Some(total);
    }
    if let Some(used) = peer.vram_used_bytes {
        gpu.vram_used_bytes = Some(used);
    }
    gpu.utilization_percent = None;
    gpu.temperature_c = None;
    gpu.fan_speed_percent = None;
    Some(hw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_control() -> SwarmControl {
        let config = Config::default();
        let identity = NodeId::from_bytes([1u8; 32]);
        let scheduler = Arc::new(SchedulingEngine::new());
        let vram_broker = Arc::new(VramBroker::new(config.vram.clone()));
        let registry = Arc::new(RwLock::new(ModelRegistry::new()));
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("t.db")).unwrap());
        // Keep the temp dir alive for the store.
        std::mem::forget(dir);
        SwarmControl::new(config, identity, scheduler, vram_broker, store, registry)
    }

    fn peer(id: u8) -> PeerInfo {
        PeerInfo {
            node_id: NodeId::from_bytes([id; 32]),
            name: "peer".into(),
            address: "10.0.0.2".parse().unwrap(),
            api_port: 8080,
            models: vec!["llama-3.1-8b".into()],
            gpu_vendor: Some("nvidia".into()),
            vram_total_bytes: Some(8_000_000_000),
            vram_used_bytes: Some(1_000_000_000),
            rpc_port: 0,
            inference_port: 1234,
            sig: format!("sig-{id}"),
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
        let config = Config::default();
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
        let mut again = peer(2);
        again.sig = "sig-2-revoked".into();
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(again));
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

    #[test]
    fn rediscovery_keeps_a_probed_link_and_beacon_vram() {
        let c = test_control();
        let p = peer(2);
        let id = p.node_id;
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(p));
        let hw = c.node_info(&id).unwrap().hardware.unwrap();
        assert_eq!(hw.gpus[0].vram_total_bytes, Some(8_000_000_000));
        assert_eq!(hw.gpus[0].utilization_percent, None);
        assert_eq!(hw.gpus[0].temperature_c, None);
        assert_eq!(hw.gpus[0].fan_speed_percent, None);
        c.update_link(
            id,
            LinkProbeResult {
                peer_node_id: id,
                latency_ms: 1.5,
                bandwidth_mbps: 900.0,
                class: crate::hardware::traits::LinkClass::GigE,
                error: None,
                measured_at: 1,
            },
        );
        let mut again = peer(2);
        again.sig = "sig-2-again".into();
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(again));
        let stored = c.node_info(&id).unwrap().link.unwrap();
        assert!((stored.latency_ms - 1.5).abs() < f32::EPSILON);
        assert_eq!(stored.class, crate::hardware::traits::LinkClass::GigE);
        assert_eq!(c.node_info(&id).unwrap().trust, TrustState::Unknown);
    }

    #[test]
    fn replayed_beacon_does_not_move_a_trusted_peer() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        let mut moved = peer(2);
        moved.sig = "sig-2-moved".into();
        moved.address = "10.9.9.9".parse().unwrap();
        moved.api_port = 9090;
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(moved));
        let info = c.node_info(&id).unwrap();
        assert_eq!(info.address, "10.0.0.2".parse::<IpAddr>().unwrap());
        assert_eq!(info.api_port, 8080);
        assert_eq!(info.trust, TrustState::Trusted);
        assert_eq!(info.pending_address.map(|p| p.0), Some("10.9.9.9".parse().unwrap()));
        assert!(c.accept_pending_address(id));
        assert_eq!(c.node_info(&id).unwrap().address, "10.9.9.9".parse::<IpAddr>().unwrap());
        assert!(c.node_info(&id).unwrap().pending_address.is_none());
    }

    #[test]
    fn a_restart_keeps_the_pinned_address() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        let c2 = SwarmControl::new(
            Config::default(),
            NodeId::from_bytes([1u8; 32]),
            Arc::new(SchedulingEngine::new()),
            Arc::new(VramBroker::new(Default::default())),
            Arc::clone(&c.store()),
            Arc::new(RwLock::new(ModelRegistry::new())),
        );
        let mut moved = peer(2);
        moved.sig = "sig-2-after-restart".into();
        moved.address = "10.9.9.9".parse().unwrap();
        c2.handle_discovery_event(DiscoveryEvent::PeerDiscovered(moved));
        let info = c2.node_info(&id).unwrap();
        assert_eq!(info.address, "10.0.0.2".parse::<IpAddr>().unwrap());
        assert_eq!(info.trust, TrustState::Trusted);
        assert_eq!(info.pending_address.map(|p| p.0), Some("10.9.9.9".parse().unwrap()));
    }

    #[test]
    fn an_untrusted_peer_can_still_change_address() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        let mut moved = peer(2);
        moved.sig = "sig-2-new-address".into();
        moved.address = "10.9.9.9".parse().unwrap();
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(moved));
        assert_eq!(c.node_info(&id).unwrap().address, "10.9.9.9".parse::<IpAddr>().unwrap());
        assert_eq!(c.node_info(&id).unwrap().trust, TrustState::Unknown);
    }

    #[test]
    fn reciprocal_trust_pairs_and_discovery_never_does() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        assert_eq!(c.node_info(&id).unwrap().trust, TrustState::Unknown);
        c.note_reciprocal_trust(id, true);
        assert_eq!(c.node_info(&id).unwrap().trust, TrustState::Unknown);
        c.set_trust(id, TrustState::Trusted);
        c.note_reciprocal_trust(id, true);
        assert_eq!(c.node_info(&id).unwrap().trust, TrustState::Paired);
        c.note_reciprocal_trust(id, false);
        assert_eq!(c.node_info(&id).unwrap().trust, TrustState::Trusted);
        c.set_trust(id, TrustState::Revoked);
        c.note_reciprocal_trust(id, true);
        assert!(c.node_info(&id).is_none() || c.node_info(&id).unwrap().trust == TrustState::Revoked);
    }
}
