//! Control plane: swarm registration, multi-path endpoints, heartbeats, trust,
//! and node health.

use crate::config::Config;
use crate::control::scheduler::SchedulingEngine;
use crate::control::vram_broker::VramBroker;
use crate::discovery::{
    classify_remote_ip, enumerate_interfaces, DiscoveryDiagnostics, DiscoveryEvent, NetworkType,
    PeerInfo, SubnetFilter,
};
use crate::hardware::traits::{GpuInfo, GpuVendor, HardwareSnapshot};
use crate::identity::{NodeId, TrustState};
use crate::link::{
    select_best_route, DiscoverySource, EndpointTrust, LinkMetrics, LinkProbeResult,
    LinkQualityTier, PeerEndpoint, RoutePreference, RouteSelectionPolicy,
};
use crate::registry::ModelRegistry;
use crate::store::Store;
use crate::telemetry::{hardware_sample, TelemetryHub};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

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

/// Control plane: tracks swarm membership, multi-path endpoints, health, trust,
/// and delegates scheduling and VRAM to collaborating engines.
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
    /// be applied a second time.
    seen_beacons: Mutex<HashMap<String, Instant>>,
    route_policy: RouteSelectionPolicy,
    subnet_filter: SubnetFilter,
    diagnostics: Arc<RwLock<DiscoveryDiagnostics>>,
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
        let route_policy = RouteSelectionPolicy {
            cooldown: Duration::from_secs(config.discovery.route_switch_cooldown_secs),
            hysteresis_margin: config.discovery.route_hysteresis_margin,
            min_quality_threshold: 0.25,
            max_endpoints_per_peer: 8,
            stale_endpoint_timeout: Duration::from_secs(config.discovery.peer_timeout_secs.max(30) * 6),
        };
        let subnet_filter = SubnetFilter::from_config(&config.discovery).unwrap_or_default();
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
            route_policy,
            subnet_filter,
            diagnostics: Arc::new(RwLock::new(DiscoveryDiagnostics::default())),
        };
        control.restore_pins();
        control
    }

    pub fn diagnostics(&self) -> Arc<RwLock<DiscoveryDiagnostics>> {
        Arc::clone(&self.diagnostics)
    }

    pub fn subnet_filter(&self) -> &SubnetFilter {
        &self.subnet_filter
    }

    pub fn route_policy(&self) -> &RouteSelectionPolicy {
        &self.route_policy
    }

    /// Put saved trusted addresses and endpoints in memory before any beacon arrives.
    fn restore_pins(&self) {
        let peers = match self.store.pinned_peers() {
            Ok(peers) => peers,
            Err(e) => {
                warn!(error = %e, "could not load pinned peer addresses");
                return;
            }
        };
        let local_ifaces = enumerate_interfaces();
        let mut nodes = self.nodes.write().unwrap();
        for peer in peers {
            let (iface, net_type) = classify_remote_ip(peer.address, &local_ifaces);
            let pinned_sa = SocketAddr::new(peer.address, peer.api_port);
            let mut endpoints = vec![PeerEndpoint::new(
                peer.address,
                peer.api_port,
                peer.inference_port,
                0,
                iface,
                net_type,
                DiscoverySource::Manual,
                EndpointTrust::Verified,
            )];
            if let Ok(saved) = self.store.peer_endpoints(&peer.node_id) {
                for s in saved {
                    let sa = SocketAddr::new(s.address, s.api_port);
                    if sa != pinned_sa {
                        endpoints.push(PeerEndpoint::new(
                            s.address,
                            s.api_port,
                            s.inference_port,
                            s.rpc_port,
                            s.interface_name,
                            s.network_type,
                            DiscoverySource::Manual,
                            if s.verified {
                                EndpointTrust::Verified
                            } else {
                                EndpointTrust::Candidate
                            },
                        ));
                    }
                }
            }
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
                connection_state: ConnectionState::Disconnected,
                suspended: false,
                hostname: String::new(),
                cpu_cores: None,
                last_seen_unix: unix_now(),
                last_heartbeat_unix: 0,
                last_error: String::new(),
                endpoints,
                active_endpoint: Some(pinned_sa),
                pinned_endpoint: Some(pinned_sa),
                last_route_switch: None,
                availability: PeerAvailability::Unknown,
                accepting_workloads: true,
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
            && let Some(oldest) = seen.iter().min_by_key(|(_, at)| *at).map(|(sig, _)| sig.clone())
        {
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
        let self_addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let self_ep = PeerEndpoint::new(
            self_addr,
            api_port,
            self.config.node.inference_port,
            0,
            Some("lo".into()),
            NetworkType::Loopback,
            DiscoverySource::Manual,
            EndpointTrust::Verified,
        );
        let sa = SocketAddr::new(self_addr, api_port);
        nodes.insert(
            self.identity,
            NodeInfo {
                node_id: self.identity,
                name: name.clone(),
                address: self_addr,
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
                connection_state: ConnectionState::Connected,
                suspended: false,
                hostname: host_name(),
                cpu_cores: std::thread::available_parallelism()
                    .ok()
                    .map(|n| u32::try_from(n.get()).unwrap_or(u32::MAX)),
                last_seen_unix: unix_now(),
                last_heartbeat_unix: unix_now(),
                last_error: String::new(),
                endpoints: vec![self_ep],
                active_endpoint: Some(sa),
                pinned_endpoint: Some(sa),
                last_route_switch: None,
                availability: PeerAvailability::Healthy,
                accepting_workloads: true,
            },
        );
        drop(nodes);
        if let Err(e) = self.store.upsert_node(&self.identity, &name, &os, &arch, TrustState::Trusted) {
            warn!(error = %e, "failed to persist self registration");
        }
    }

    pub fn handle_discovery_event(&self, event: DiscoveryEvent) -> Option<(NodeId, SocketAddr)> {
        match event {
            DiscoveryEvent::PeerDiscovered(peer) => self.peer_discovered(peer),
            DiscoveryEvent::EndpointLost(node_id, addr) => {
                self.endpoint_lost(node_id, addr);
                None
            }
            DiscoveryEvent::PeerLost(node_id) => {
                let mark_offline = {
                    let mut nodes = self.nodes.write().unwrap();
                    if let Some(n) = nodes.get_mut(&node_id) {
                        let recent_hb = n.last_heartbeat_unix > 0
                            && n.last_heartbeat.elapsed()
                                < Duration::from_secs(self.config.discovery.peer_timeout_secs);
                        if recent_hb {
                            info!(
                                node = %node_id,
                                "discovery beacon timed out while TCP heartbeat remains healthy; keeping peer active"
                            );
                            false
                        } else {
                            n.online = false;
                            if !n.suspended {
                                n.connection_state = ConnectionState::Unavailable;
                                n.availability = PeerAvailability::Unavailable;
                                n.last_error = "no discovery beacon before the peer timeout".into();
                            }
                            warn!(node = %node_id, "peer marked unavailable (discovery timeout)");
                            true
                        }
                    } else {
                        false
                    }
                };
                if mark_offline && let Err(e) = self.store.set_node_offline(&node_id) {
                    warn!(error = %e, "failed to mark peer offline in store");
                }
                None
            }
        }
    }

    fn endpoint_lost(&self, node_id: NodeId, addr: SocketAddr) {
        let mut nodes = self.nodes.write().unwrap();
        let Some(n) = nodes.get_mut(&node_id) else {
            return;
        };
        let recent_hb = n.last_heartbeat_unix > 0
            && n.last_heartbeat.elapsed()
                < Duration::from_secs(self.config.discovery.peer_timeout_secs);
        if let Some(ep) = n.endpoints.iter_mut().find(|ep| ep.socket_addr() == addr) {
            if recent_hb && ep.metrics.consecutive_failures == 0 && ep.metrics.sample_count > 0 {
                return;
            }
            ep.tracker.record_sample(
                false,
                None,
                None,
                None,
                None,
                Some("discovery endpoint lost".into()),
            );
            ep.metrics = ep.tracker.metrics();
        }
        if n.active_endpoint == Some(addr) {
            self.recompute_route_locked(n, RoutePreference::Balanced);
        }
        n.availability = Self::compute_availability(n);
    }

    /// Record a verified, freshly signed beacon. Trust is never granted here:
    /// it comes from what an operator previously decided (persisted), else
    /// stays `Unknown` until approved. Returns a probe target when the peer
    /// is new or its observed primary address changed.
    fn peer_discovered(&self, peer: PeerInfo) -> Option<(NodeId, SocketAddr)> {
        if !self.subnet_filter.allows_ip(peer.address) {
            return None;
        }
        let stored = self.store.node_trust(&peer.node_id).unwrap_or_else(|e| {
            warn!(error = %e, "failed to read stored trust for peer");
            None
        });
        if stored == Some(TrustState::Revoked) {
            info!(peer = %peer.node_id, "ignoring revoked peer");
            self.nodes.write().unwrap().remove(&peer.node_id);
            return None;
        }
        let trust = stored.unwrap_or(TrustState::Unknown);
        if self.remember_beacon(&peer.sig) {
            tracing::debug!(peer = %peer.node_id, "dropping a replayed beacon");
            return None;
        }

        let observed_sa = SocketAddr::new(peer.address, peer.api_port);
        let mut nodes = self.nodes.write().unwrap();
        let previous = nodes.get(&peer.node_id).cloned();
        let is_new = previous.is_none();
        let address_changed = previous
            .as_ref()
            .map(|n| n.address != peer.address || n.api_port != peer.api_port)
            .unwrap_or(true);

        // For already-trusted/paired peers, protect the pinned address from raw
        // unauthenticated UDP moves: if this endpoint is not yet Verified,
        // register it as Candidate and record `pending_address` without moving
        // `node.address` until verified by operator or signed TCP status check.
        if Self::is_routable_trust(trust)
            && let Some(prev) = previous.as_ref()
            && (prev.address != peer.address || prev.api_port != peer.api_port)
        {
            let already_verified = prev
                .endpoints
                .iter()
                .any(|ep| ep.socket_addr() == observed_sa && ep.trust == EndpointTrust::Verified);
            if let Some(current) = nodes.get_mut(&peer.node_id) {
                current.last_seen = Instant::now();
                current.last_seen_unix = unix_now();
                Self::upsert_endpoint_locked(
                    current,
                    &peer,
                    if already_verified {
                        EndpointTrust::Verified
                    } else {
                        EndpointTrust::Candidate
                    },
                    self.route_policy.max_endpoints_per_peer,
                );
                if !already_verified {
                    current.pending_address = Some((peer.address, peer.api_port, peer.inference_port));
                    warn!(
                        peer = %peer.node_id,
                        pinned = %prev.address,
                        observed = %peer.address,
                        "recorded candidate endpoint for trusted peer without moving pinned primary"
                    );
                } else {
                    self.recompute_route_locked(current, RoutePreference::Balanced);
                    current.availability = Self::compute_availability(current);
                }
            }
            return None;
        }

        let link = if address_changed {
            None
        } else {
            previous.as_ref().and_then(|n| n.link.clone())
        };
        let hardware = beacon_hardware(previous.as_ref().and_then(|n| n.hardware.clone()), &peer);
        let suspended = previous.as_ref().is_some_and(|n| n.suspended);
        let connection_state = if suspended {
            ConnectionState::Disconnected
        } else if address_changed || previous.is_none() {
            ConnectionState::Connecting
        } else {
            previous.as_ref().map(|n| n.connection_state).unwrap_or(ConnectionState::Connecting)
        };
        let now = unix_now();

        let mut endpoints = previous.as_ref().map(|n| n.endpoints.clone()).unwrap_or_default();
        let ep_trust = if Self::is_routable_trust(trust) && !address_changed {
            EndpointTrust::Verified
        } else {
            EndpointTrust::Candidate
        };
        let mut temp_node = NodeInfo {
            node_id: peer.node_id,
            name: peer.name.clone(),
            address: peer.address,
            api_port: peer.api_port,
            os: previous
                .as_ref()
                .map(|n| n.os.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".into()),
            arch: previous
                .as_ref()
                .map(|n| n.arch.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".into()),
            trust,
            online: !suspended && connection_state == ConnectionState::Connected,
            last_seen: Instant::now(),
            last_heartbeat: previous.as_ref().map(|n| n.last_heartbeat).unwrap_or_else(Instant::now),
            hardware: hardware.clone(),
            link,
            rpc_port: peer.rpc_port,
            inference_port: peer.inference_port,
            roles: previous.as_ref().map(|n| n.roles.clone()).unwrap_or_default(),
            health_score: previous.as_ref().map(|n| n.health_score).unwrap_or(0.5),
            consecutive_failures: previous.as_ref().map(|n| n.consecutive_failures).unwrap_or(0),
            quarantined_until: previous.as_ref().and_then(|n| n.quarantined_until),
            pending_address: None,
            connection_state,
            suspended,
            hostname: previous.as_ref().map(|n| n.hostname.clone()).unwrap_or_default(),
            cpu_cores: previous.as_ref().and_then(|n| n.cpu_cores),
            last_seen_unix: now,
            last_heartbeat_unix: previous.as_ref().map(|n| n.last_heartbeat_unix).unwrap_or(0),
            last_error: if suspended {
                previous.as_ref().map(|n| n.last_error.clone()).unwrap_or_default()
            } else if address_changed {
                String::new()
            } else {
                previous.as_ref().map(|n| n.last_error.clone()).unwrap_or_default()
            },
            endpoints: std::mem::take(&mut endpoints),
            active_endpoint: previous
                .as_ref()
                .and_then(|n| n.active_endpoint)
                .filter(|_| !address_changed)
                .or(Some(observed_sa)),
            pinned_endpoint: previous
                .as_ref()
                .and_then(|n| n.pinned_endpoint)
                .or_else(|| Self::is_routable_trust(trust).then_some(observed_sa)),
            last_route_switch: previous.as_ref().and_then(|n| n.last_route_switch),
            availability: previous
                .as_ref()
                .map(|n| n.availability)
                .unwrap_or(PeerAvailability::Unknown),
            accepting_workloads: previous.as_ref().is_none_or(|n| n.accepting_workloads),
        };
        Self::upsert_endpoint_locked(
            &mut temp_node,
            &peer,
            ep_trust,
            self.route_policy.max_endpoints_per_peer,
        );
        temp_node.availability = Self::compute_availability(&temp_node);
        nodes.insert(peer.node_id, temp_node);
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
            let _ = self.store.upsert_peer_endpoint(
                &peer.node_id,
                peer.address,
                peer.api_port,
                peer.inference_port,
                peer.rpc_port,
                peer.interface.as_deref(),
                peer.network_type,
                true,
            );
        }
        address_changed.then_some((peer.node_id, observed_sa))
    }

    fn upsert_endpoint_locked(
        node: &mut NodeInfo,
        peer: &PeerInfo,
        min_trust: EndpointTrust,
        max_endpoints: usize,
    ) {
        let sa = SocketAddr::new(peer.address, peer.api_port);
        if let Some(existing) = node.endpoints.iter_mut().find(|ep| ep.socket_addr() == sa) {
            existing.last_seen = Instant::now();
            existing.last_seen_unix = unix_now();
            existing.inference_port = peer.inference_port;
            existing.rpc_port = peer.rpc_port;
            if peer.interface.is_some() {
                existing.interface = peer.interface.clone();
            }
            if peer.network_type != NetworkType::Unknown {
                existing.network_type = peer.network_type;
            }
            existing.source = peer.source;
            if min_trust == EndpointTrust::Verified {
                existing.trust = EndpointTrust::Verified;
            }
            return;
        }
        if node.endpoints.len() >= max_endpoints {
            // Prefer evicting an unverified/non-active/non-pinned oldest endpoint.
            let victim_idx = node
                .endpoints
                .iter()
                .enumerate()
                .filter(|(_, ep)| {
                    Some(ep.socket_addr()) != node.active_endpoint
                        && Some(ep.socket_addr()) != node.pinned_endpoint
                })
                .min_by_key(|(_, ep)| (ep.trust == EndpointTrust::Verified, ep.last_seen))
                .map(|(idx, _)| idx);
            if let Some(idx) = victim_idx {
                node.endpoints.remove(idx);
            }
        }
        node.endpoints.push(PeerEndpoint::new(
            peer.address,
            peer.api_port,
            peer.inference_port,
            peer.rpc_port,
            peer.interface.clone(),
            peer.network_type,
            peer.source,
            min_trust,
        ));
    }

    fn recompute_route_locked(&self, node: &mut NodeInfo, pref: RoutePreference) {
        let now = Instant::now();
        let Some(sel) = select_best_route(
            &node.endpoints,
            node.active_endpoint,
            node.last_route_switch,
            pref,
            &self.route_policy,
            now,
        ) else {
            return;
        };
        if sel.switched {
            let prev = node.active_endpoint;
            node.active_endpoint = Some(sel.primary);
            node.last_route_switch = Some(now);
            if let Some(ep) = node.endpoints.iter_mut().find(|e| e.socket_addr() == sel.primary) {
                if prev.is_some() && prev != Some(sel.primary) {
                    ep.flap_count = ep.flap_count.saturating_add(1);
                    ep.last_state_change = Some(now);
                }
                node.address = ep.address;
                node.api_port = ep.api_port;
                node.inference_port = ep.inference_port;
                node.rpc_port = ep.rpc_port;
                if ep.metrics.sample_count > 0 {
                    node.link = Some(link_result_from_metrics(node.node_id, ep.socket_addr(), &ep.metrics));
                }
            }
            if prev.is_some() && prev != Some(sel.primary) {
                info!(
                    node = %node.node_id,
                    from = ?prev,
                    to = %sel.primary,
                    reason = %sel.reason,
                    "switched peer active route"
                );
            }
        } else if let Some(ep) = node.endpoints.iter().find(|e| e.socket_addr() == sel.primary) {
            node.address = ep.address;
            node.api_port = ep.api_port;
            node.inference_port = ep.inference_port;
            node.rpc_port = ep.rpc_port;
            if ep.metrics.sample_count > 0 {
                node.link = Some(link_result_from_metrics(node.node_id, ep.socket_addr(), &ep.metrics));
            }
        }
    }

    fn compute_availability(n: &NodeInfo) -> PeerAvailability {
        if n.suspended {
            return PeerAvailability::Unavailable;
        }
        if !n.accepting_workloads && n.connection_state == ConnectionState::Connected {
            return PeerAvailability::NotAcceptingWorkloads;
        }
        match n.connection_state {
            ConnectionState::Unknown | ConnectionState::Connecting => PeerAvailability::Unknown,
            ConnectionState::Unavailable => PeerAvailability::Unavailable,
            ConnectionState::Disconnected => PeerAvailability::TemporarilyUnreachable,
            ConnectionState::Connected => {
                if n.consecutive_failures > 0 {
                    return PeerAvailability::TemporarilyUnreachable;
                }
                let active_ep = n
                    .active_endpoint
                    .and_then(|addr| n.endpoints.iter().find(|ep| ep.socket_addr() == addr));
                if let Some(ep) = active_ep
                    && ep.metrics.sample_count > 0
                {
                    match ep.metrics.quality_tier {
                        LinkQualityTier::Poor => return PeerAvailability::Degraded,
                        LinkQualityTier::Fair if ep.metrics.packet_loss_ratio > 0.05 => {
                            return PeerAvailability::Degraded;
                        }
                        LinkQualityTier::Unavailable => {
                            return PeerAvailability::TemporarilyUnreachable;
                        }
                        _ => {}
                    }
                }
                if let (Some(pin), Some(act)) = (n.pinned_endpoint, n.active_endpoint)
                    && pin != act
                {
                    return PeerAvailability::FailoverActive;
                }
                PeerAvailability::Healthy
            }
        }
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
            let sa = SocketAddr::new(address, api_port);
            if let Some(ep) = node.endpoints.iter_mut().find(|e| e.socket_addr() == sa) {
                ep.trust = EndpointTrust::Verified;
                ep.inference_port = inference_port;
            } else {
                let local_ifaces = enumerate_interfaces();
                let (iface, net_type) = classify_remote_ip(address, &local_ifaces);
                node.endpoints.push(PeerEndpoint::new(
                    address,
                    api_port,
                    inference_port,
                    node.rpc_port,
                    iface,
                    net_type,
                    DiscoverySource::Manual,
                    EndpointTrust::Verified,
                ));
            }
            node.address = address;
            node.api_port = api_port;
            node.inference_port = inference_port;
            node.active_endpoint = Some(sa);
            node.pinned_endpoint = Some(sa);
            node.link = None;
            node.connection_state = ConnectionState::Connecting;
            node.availability = PeerAvailability::Unknown;
            node.online = false;
            (address, api_port, inference_port)
        };
        self.persist_pin(node_id, accepted.0, accepted.1, accepted.2);
        let _ = self.store.upsert_peer_endpoint(
            &node_id,
            accepted.0,
            accepted.1,
            accepted.2,
            0,
            None,
            NetworkType::Unknown,
            true,
        );
        true
    }

    /// Register or promote a cryptographically verified endpoint on an existing peer.
    #[allow(clippy::too_many_arguments)]
    pub fn register_verified_endpoint(
        &self,
        node_id: NodeId,
        address: IpAddr,
        api_port: u16,
        inference_port: u16,
        rpc_port: u16,
        interface: Option<String>,
        network_type: NetworkType,
        source: DiscoverySource,
    ) -> bool {
        if address.is_unspecified() || api_port == 0 || !self.subnet_filter.allows_ip(address) {
            return false;
        }
        let sa = SocketAddr::new(address, api_port);
        let (iface, net_type) = if interface.is_some() || network_type != NetworkType::Unknown {
            (interface, network_type)
        } else {
            let local_ifaces = enumerate_interfaces();
            classify_remote_ip(address, &local_ifaces)
        };

        let updated = {
            let mut nodes = self.nodes.write().unwrap();
            let Some(node) = nodes.get_mut(&node_id) else {
                return false;
            };
            if let Some(ep) = node.endpoints.iter_mut().find(|e| e.socket_addr() == sa) {
                ep.trust = EndpointTrust::Verified;
                ep.last_seen = Instant::now();
                ep.last_seen_unix = unix_now();
                if inference_port != 0 {
                    ep.inference_port = inference_port;
                }
                if rpc_port != 0 {
                    ep.rpc_port = rpc_port;
                }
                if iface.is_some() {
                    ep.interface = iface.clone();
                }
                if net_type != NetworkType::Unknown {
                    ep.network_type = net_type;
                }
                ep.source = source;
            } else {
                if node.endpoints.len() >= self.route_policy.max_endpoints_per_peer {
                    let victim = node
                        .endpoints
                        .iter()
                        .enumerate()
                        .filter(|(_, ep)| {
                            Some(ep.socket_addr()) != node.active_endpoint
                                && Some(ep.socket_addr()) != node.pinned_endpoint
                        })
                        .min_by_key(|(_, ep)| (ep.trust == EndpointTrust::Verified, ep.last_seen))
                        .map(|(i, _)| i);
                    if let Some(i) = victim {
                        node.endpoints.remove(i);
                    }
                }
                node.endpoints.push(PeerEndpoint::new(
                    address,
                    api_port,
                    if inference_port == 0 { 1234 } else { inference_port },
                    rpc_port,
                    iface.clone(),
                    net_type,
                    source,
                    EndpointTrust::Verified,
                ));
            }
            if node
                .pending_address
                .is_some_and(|(pa, pp, _)| pa == address && pp == api_port)
            {
                node.pending_address = None;
            }
            if node.pinned_endpoint.is_none() {
                node.pinned_endpoint = Some(sa);
            }
            self.recompute_route_locked(node, RoutePreference::Balanced);
            node.availability = Self::compute_availability(node);
            true
        };
        if updated {
            let _ = self.store.upsert_peer_endpoint(
                &node_id,
                address,
                api_port,
                if inference_port == 0 { 1234 } else { inference_port },
                rpc_port,
                iface.as_deref(),
                net_type,
                true,
            );
        }
        updated
    }

    /// Record a heartbeat/connectivity/probe observation for a specific endpoint
    /// and re-evaluate multi-path route selection.
    #[allow(clippy::too_many_arguments)]
    pub fn record_endpoint_observation(
        &self,
        node_id: NodeId,
        endpoint: SocketAddr,
        ok: bool,
        rtt_ms: Option<f32>,
        connect_ms: Option<f32>,
        heartbeat_ms: Option<f32>,
        bandwidth_mbps: Option<f32>,
        error: Option<String>,
    ) {
        let publish = {
            let mut nodes = self.nodes.write().unwrap();
            let Some(node) = nodes.get_mut(&node_id) else {
                return;
            };
            let now = Instant::now();
            if let Some(ep) = node.endpoints.iter_mut().find(|e| e.socket_addr() == endpoint) {
                ep.tracker
                    .record_sample(ok, rtt_ms, connect_ms, heartbeat_ms, bandwidth_mbps, error);
                ep.metrics = ep.tracker.metrics();
                if ok {
                    ep.last_seen = now;
                    ep.last_seen_unix = unix_now();
                    ep.clear_backoff();
                } else {
                    ep.record_backoff(now);
                }
            }
            self.recompute_route_locked(node, RoutePreference::Balanced);
            node.availability = Self::compute_availability(node);
            node.hardware.clone().map(|hw| (hw, node.link.clone()))
        };
        if let Some((hw, link)) = publish {
            self.telemetry.publish(hardware_sample(node_id, hw, link.as_ref()));
        }
    }

    /// Record a full or lightweight TCP `LinkProbeResult` on a specific endpoint.
    pub fn record_endpoint_probe(&self, node_id: NodeId, endpoint: SocketAddr, result: LinkProbeResult) {
        let publish = {
            let mut nodes = self.nodes.write().unwrap();
            let Some(node) = nodes.get_mut(&node_id) else {
                return;
            };
            let now = Instant::now();
            if let Some(ep) = node.endpoints.iter_mut().find(|e| e.socket_addr() == endpoint) {
                ep.tracker.record_probe_result(&result);
                ep.metrics = ep.tracker.metrics();
                if result.bandwidth_mbps > 0.0 {
                    ep.last_bandwidth_probe = Some(now);
                }
                if result.error.is_none() {
                    ep.clear_backoff();
                } else {
                    ep.record_backoff(now);
                }
            }
            if node.active_endpoint == Some(endpoint) || node.active_endpoint.is_none() {
                node.link = Some(result);
            }
            self.recompute_route_locked(node, RoutePreference::Balanced);
            node.availability = Self::compute_availability(node);
            node.hardware.clone().map(|hw| (hw, node.link.clone()))
        };
        if let Some((hw, link)) = publish {
            self.telemetry.publish(hardware_sample(node_id, hw, link.as_ref()));
        }
    }

    /// Return ordered `[primary, backup1, ...]` endpoints for `node_id` given a workload preference.
    pub fn select_endpoints_for(&self, node_id: &NodeId, pref: RoutePreference) -> Vec<PeerEndpoint> {
        let nodes = self.nodes.read().unwrap();
        let Some(node) = nodes.get(node_id) else {
            return Vec::new();
        };
        let now = Instant::now();
        if let Some(sel) = select_best_route(
            &node.endpoints,
            node.active_endpoint,
            node.last_route_switch,
            pref,
            &self.route_policy,
            now,
        ) {
            let mut ordered = Vec::with_capacity(1 + sel.backups.len());
            if let Some(primary) = node.endpoints.iter().find(|e| e.socket_addr() == sel.primary) {
                ordered.push(primary.clone());
            }
            for backup in sel.backups {
                if let Some(ep) = node.endpoints.iter().find(|e| e.socket_addr() == backup) {
                    ordered.push(ep.clone());
                }
            }
            return ordered;
        }
        node.endpoints.clone()
    }

    /// Remove stale candidate or long-unreachable secondary endpoints without
    /// deleting the active or pinned endpoint.
    pub fn prune_stale_endpoints(&self) {
        let timeout = self.route_policy.stale_endpoint_timeout;
        let mut to_remove: Vec<(NodeId, IpAddr, u16)> = Vec::new();
        {
            let mut nodes = self.nodes.write().unwrap();
            for (id, node) in nodes.iter_mut() {
                if *id == self.identity {
                    continue;
                }
                let active = node.active_endpoint;
                let pinned = node.pinned_endpoint;
                node.endpoints.retain(|ep| {
                    let sa = ep.socket_addr();
                    if Some(sa) == active || Some(sa) == pinned {
                        return true;
                    }
                    let stale = ep.last_seen.elapsed() > timeout
                        && (ep.trust == EndpointTrust::Candidate
                            || ep.metrics.quality_tier == LinkQualityTier::Unavailable);
                    if stale {
                        to_remove.push((*id, ep.address, ep.api_port));
                    }
                    !stale
                });
            }
        }
        for (id, addr, port) in to_remove {
            let _ = self.store.remove_peer_endpoint(&id, addr, port);
        }
    }

    /// Mark whether a node is currently accepting new workloads.
    pub fn set_accepting_workloads(&self, node_id: NodeId, accepting: bool) -> bool {
        let mut nodes = self.nodes.write().unwrap();
        let Some(n) = nodes.get_mut(&node_id) else {
            return false;
        };
        n.accepting_workloads = accepting;
        n.availability = Self::compute_availability(n);
        true
    }

    pub fn heartbeat(&self, node_id: NodeId) {
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            n.online = true;
            n.last_seen = Instant::now();
            n.last_heartbeat = Instant::now();
            let now = unix_now();
            n.last_seen_unix = now;
            n.last_heartbeat_unix = now;
            n.last_error.clear();
            n.consecutive_failures = n.consecutive_failures.saturating_sub(1);
            n.health_score = (n.health_score + 0.1).min(1.0);
            n.availability = Self::compute_availability(n);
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
        let endpoint = link.endpoint.or_else(|| {
            self.nodes
                .read()
                .unwrap()
                .get(&node_id)
                .map(|n| SocketAddr::new(n.address, n.api_port))
        });
        if let Some(ep_addr) = endpoint
            && ep_addr.port() != 0
        {
            self.record_endpoint_probe(node_id, ep_addr, link);
            return;
        }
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
            && !n.roles.contains(&role)
        {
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
                Some(n) => {
                    n.trust = trust;
                    if Self::is_routable_trust(trust) {
                        let primary_sa = SocketAddr::new(n.address, n.api_port);
                        if n.api_port != 0 && !n.address.is_unspecified() {
                            if n.pinned_endpoint.is_none() {
                                n.pinned_endpoint = Some(primary_sa);
                            }
                            if n.active_endpoint.is_none() {
                                n.active_endpoint = Some(primary_sa);
                            }
                            for ep in &mut n.endpoints {
                                if ep.socket_addr() == primary_sa {
                                    ep.trust = EndpointTrust::Verified;
                                }
                            }
                        }
                    }
                }
                None => {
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
                            connection_state: ConnectionState::Disconnected,
                            suspended: false,
                            hostname: String::new(),
                            cpu_cores: None,
                            last_seen_unix: unix_now(),
                            last_heartbeat_unix: 0,
                            last_error: String::new(),
                            endpoints: Vec::new(),
                            active_endpoint: None,
                            pinned_endpoint: None,
                            last_route_switch: None,
                            availability: PeerAvailability::Unavailable,
                            accepting_workloads: false,
                        },
                    );
                }
            }
        }
        let info = self.nodes.read().unwrap().get(&node_id).cloned();
        let (name, os, arch) = info.as_ref().map_or_else(
            || (node_id.short(), String::new(), String::new()),
            |n| (n.name.clone(), n.os.clone(), n.arch.clone()),
        );
        if let Err(e) = self.store.upsert_node(&node_id, &name, &os, &arch, trust) {
            error!(error = %e, "failed to persist trust decision");
        }
        if Self::is_routable_trust(trust) {
            if let Some(node) = info {
                self.persist_pin(node_id, node.address, node.api_port, node.inference_port);
                if node.api_port != 0 && !node.address.is_unspecified() {
                    let _ = self.store.upsert_peer_endpoint(
                        &node_id,
                        node.address,
                        node.api_port,
                        node.inference_port,
                        node.rpc_port,
                        None,
                        NetworkType::Unknown,
                        true,
                    );
                }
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
            n.availability = Self::compute_availability(n);
        }
    }

    pub fn record_recovery(&self, node_id: NodeId) {
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            n.consecutive_failures = 0;
            n.quarantined_until = None;
            n.health_score = (n.health_score + 0.2).min(1.0);
            n.availability = Self::compute_availability(n);
        }
    }

    /// Whether a node may receive routed work: explicitly approved only.
    pub fn is_routable_trust(trust: TrustState) -> bool {
        matches!(trust, TrustState::Trusted | TrustState::Paired)
    }

    /// A peer is eligible for work only after trust, a successful probe,
    /// clean health, and `accepting_workloads == true`.
    pub fn execution_ready(&self, node_id: &NodeId) -> bool {
        if *node_id == self.identity {
            return self
                .node_info(node_id)
                .is_some_and(|n| n.online && !n.suspended && n.accepting_workloads);
        }
        self.node_info(node_id).is_some_and(|n| Self::ready(&n))
    }

    fn ready(n: &NodeInfo) -> bool {
        n.connection_state == ConnectionState::Connected
            && !n.suspended
            && n.accepting_workloads
            && n.is_healthy()
            && Self::is_routable_trust(n.trust)
    }

    /// Keep the peer in the table but stop sending it work until reconnect.
    pub fn suspend(&self, node_id: NodeId) -> bool {
        let mut nodes = self.nodes.write().unwrap();
        let Some(n) = nodes.get_mut(&node_id) else {
            return false;
        };
        n.suspended = true;
        n.online = false;
        n.connection_state = ConnectionState::Disconnected;
        n.availability = PeerAvailability::Unavailable;
        n.last_error = "disconnected by operator".into();
        true
    }

    /// Clear an operator disconnect and wait for the next probe.
    pub fn prepare_reconnect(&self, node_id: NodeId) -> bool {
        let mut nodes = self.nodes.write().unwrap();
        let Some(n) = nodes.get_mut(&node_id) else {
            return false;
        };
        n.suspended = false;
        n.consecutive_failures = 0;
        n.quarantined_until = None;
        n.health_score = n.health_score.max(0.5);
        n.connection_state = ConnectionState::Connecting;
        n.availability = PeerAvailability::Unknown;
        n.online = false;
        n.last_error.clear();
        for ep in &mut n.endpoints {
            ep.clear_backoff();
        }
        true
    }

    pub fn set_last_error(&self, node_id: NodeId, error: &str) {
        if let Some(n) = self.nodes.write().unwrap().get_mut(&node_id) {
            n.last_error = error.to_string();
        }
    }

    /// Fold a signed `/api/node/status` body into the peer record and its model inventory.
    pub fn apply_remote_status(&self, node_id: NodeId, status: &crate::control::swarm_broker::NodeStatus) {
        let hardware = {
            let mut nodes = self.nodes.write().unwrap();
            let Some(n) = nodes.get_mut(&node_id) else {
                return;
            };
            if !status.hostname.is_empty() {
                n.hostname = status.hostname.clone();
            }
            if !status.os.is_empty() {
                n.os = status.os.clone();
            }
            if !status.arch.is_empty() {
                n.arch = status.arch.clone();
            }
            if let Some(cores) = status.cpu_cores {
                n.cpu_cores = Some(cores);
            }
            let mut hw = n.hardware.clone().unwrap_or_default();
            if status.cpu_utilization_percent.is_some() {
                hw.cpu_utilization_percent = status.cpu_utilization_percent;
            }
            if status.ram_total_bytes.is_some() {
                hw.ram_total_bytes = status.ram_total_bytes;
            }
            if status.ram_available_bytes.is_some() {
                hw.ram_available_bytes = status.ram_available_bytes;
            }
            if !status.gpus.is_empty() {
                hw.gpus = status.gpus.clone();
            } else if status.vram_total_bytes > 0 {
                if hw.gpus.is_empty() {
                    hw.gpus.push(GpuInfo::default());
                }
                hw.gpus[0].vram_total_bytes = Some(status.vram_total_bytes);
                hw.gpus[0].vram_used_bytes =
                    Some(status.vram_total_bytes.saturating_sub(status.vram_available_bytes));
            }
            n.hardware = Some(hw.clone());
            hw
        };
        self.telemetry.publish(hardware_sample(node_id, hardware, None));

        if !status.models.is_empty() {
            let entries: Vec<crate::registry::ModelEntry> = status
                .models
                .iter()
                .map(|model| {
                    let mut entry =
                        crate::registry::ModelEntry::new(model.identifier.clone(), model.identifier.clone());
                    entry.host_node = Some(node_id);
                    entry.memory_requirement_bytes = model.size_bytes;
                    if let Some(existing) = self.registry.read().unwrap().get(&model.identifier) {
                        entry.roles = existing.roles.clone();
                        entry.quantization = existing.quantization.clone();
                        entry.context_window = existing.context_window;
                        entry.capabilities = existing.capabilities.clone();
                        entry.load_state = existing.load_state;
                        entry.format = existing.format.clone();
                    }
                    entry
                })
                .collect();
            self.registry.write().unwrap().replace_node_models(node_id, entries);
        }
        let loaded: std::collections::HashSet<String> =
            status.models_loaded.iter().map(|model| model.identifier.clone()).collect();
        let ids: Vec<String> = self
            .registry
            .read()
            .unwrap()
            .models_on_node(&node_id)
            .iter()
            .map(|model| model.id.clone())
            .collect();
        let mut registry = self.registry.write().unwrap();
        for id in ids {
            let state = if loaded.contains(&id) {
                crate::registry::LoadState::Loaded
            } else {
                crate::registry::LoadState::Unloaded
            };
            registry.set_load_state(&id, node_id, state);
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
            .filter(|n| n.node_id != self.identity && !excluded.contains(&n.node_id) && Self::ready(n))
            .cloned()
            .collect()
    }

    pub fn node_info(&self, node_id: &NodeId) -> Option<NodeInfo> {
        self.nodes.read().unwrap().get(node_id).cloned()
    }

    pub fn connection_state(&self, node_id: &NodeId) -> Option<ConnectionState> {
        self.nodes.read().unwrap().get(node_id).map(|n| n.connection_state)
    }

    pub fn set_connection_state(&self, node_id: NodeId, state: ConnectionState) {
        let publish = {
            let mut nodes = self.nodes.write().unwrap();
            let Some(n) = nodes.get_mut(&node_id) else {
                return;
            };
            if n.suspended && state == ConnectionState::Connected {
                return;
            }
            n.connection_state = state;
            n.online = state == ConnectionState::Connected;
            n.availability = Self::compute_availability(n);
            n.hardware.clone().map(|hw| (hw, n.link.clone()))
        };
        if let Some((hw, link)) = publish {
            self.telemetry.publish(hardware_sample(node_id, hw, link.as_ref()));
        }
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

    pub fn remove_node(&self, node_id: NodeId) -> bool {
        if node_id == self.identity {
            return false;
        }
        let removed = self.nodes.write().unwrap().remove(&node_id).is_some();
        if removed {
            let _ = self.store.set_node_trust(&node_id, TrustState::Unknown);
            let _ = self.store.clear_pinned_endpoint(&node_id);
            let _ = self.store.clear_peer_endpoints(&node_id);
        }
        removed
    }

    pub fn registry(&self) -> Arc<RwLock<ModelRegistry>> {
        Arc::clone(&self.registry)
    }
}

fn link_result_from_metrics(
    node_id: NodeId,
    endpoint: SocketAddr,
    m: &LinkMetrics,
) -> LinkProbeResult {
    LinkProbeResult {
        peer_node_id: node_id,
        latency_ms: m.rtt_ms.unwrap_or(0.0),
        bandwidth_mbps: m.throughput_mbps.unwrap_or(0.0),
        class: m.link_class,
        error: m.last_error.clone(),
        measured_at: m.last_measured_unix,
        endpoint: Some(endpoint),
        jitter_ms: m.jitter_ms,
        packet_loss_ratio: Some(m.packet_loss_ratio),
        connect_time_ms: m.connect_time_ms,
        quality_score: Some(m.quality_score),
        quality_tier: Some(m.quality_tier),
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
    Some(hw)
}

fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn host_name() -> String {
    hostname::get()
        .ok()
        .and_then(|name| name.into_string().ok())
        .unwrap_or_default()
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
            source: DiscoverySource::UdpBroadcast,
            interface: None,
            network_type: NetworkType::Ethernet,
        }
    }

    #[test]
    fn discovered_peer_is_not_schedulable_until_approved() {
        let c = test_control();
        c.register_self("self".into(), "linux".into(), "x86_64".into(), 8080);
        let p = peer(2);
        let id = p.node_id;
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(p));
        assert!(c.schedulable_nodes().is_empty());
        assert!(c.registry().read().unwrap().get("llama-3.1-8b").is_some());

        c.set_trust(id, TrustState::Trusted);
        assert!(c.schedulable_nodes().is_empty(), "trust alone is not a successful probe");
        c.set_connection_state(id, ConnectionState::Connected);
        let schedulable = c.schedulable_nodes();
        assert_eq!(schedulable[0].name, "peer");
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        assert_eq!(c.schedulable_nodes().len(), 1);
    }

    #[test]
    fn trust_decision_survives_a_new_control_instance() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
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
        assert_eq!(c2.node_info(&id).unwrap().trust, TrustState::Trusted);
        assert!(c2.schedulable_nodes().is_empty());
        c2.set_connection_state(id, ConnectionState::Connected);
        assert_eq!(c2.schedulable_nodes().len(), 1);
    }

    #[test]
    fn revoked_peer_is_dropped_and_stays_dropped() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        c.set_connection_state(id, ConnectionState::Connected);
        assert_eq!(c.schedulable_nodes().len(), 1);
        c.set_trust(id, TrustState::Revoked);
        assert!(c.schedulable_nodes().is_empty());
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
        assert!(c.schedulable_nodes().is_empty());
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
                endpoint: None,
                jitter_ms: None,
                packet_loss_ratio: None,
                connect_time_ms: None,
                quality_score: None,
                quality_tier: None,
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

    #[test]
    fn discovery_timeout_marks_the_peer_unavailable() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.handle_discovery_event(DiscoveryEvent::PeerLost(id));
        let info = c.node_info(&id).unwrap();
        assert!(!info.online);
        assert_eq!(info.connection_state, ConnectionState::Unavailable);
        assert!(!info.last_error.is_empty());
        assert!(c.schedulable_nodes().is_empty());
    }

    #[test]
    fn discovery_timeout_keeps_peer_online_when_tcp_heartbeat_is_recent() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        c.heartbeat(id);
        c.set_connection_state(id, ConnectionState::Connected);
        c.handle_discovery_event(DiscoveryEvent::PeerLost(id));
        let info = c.node_info(&id).unwrap();
        assert!(info.online);
        assert_eq!(info.connection_state, ConnectionState::Connected);
        assert_eq!(c.schedulable_nodes().len(), 1);
    }

    #[test]
    fn operator_disconnect_stays_down_until_reconnect() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        c.set_connection_state(id, ConnectionState::Connected);
        assert_eq!(c.schedulable_nodes().len(), 1);
        assert!(c.suspend(id));
        c.set_connection_state(id, ConnectionState::Connected);
        assert!(c.schedulable_nodes().is_empty());
        assert!(c.prepare_reconnect(id));
        c.set_connection_state(id, ConnectionState::Connected);
        assert_eq!(c.schedulable_nodes().len(), 1);
    }

    #[test]
    fn connection_state_defaults_and_updates() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        assert_eq!(c.connection_state(&id), Some(ConnectionState::Connecting));

        c.set_connection_state(id, ConnectionState::Connected);
        assert_eq!(c.connection_state(&id), Some(ConnectionState::Connected));

        c.set_connection_state(id, ConnectionState::Unavailable);
        assert_eq!(c.connection_state(&id), Some(ConnectionState::Unavailable));

        assert_eq!(c.connection_state(&NodeId::from_bytes([99u8; 32])), None);
    }

    #[test]
    fn remove_node_drops_memory_and_persistence() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        c.store().set_pinned_endpoint(&id, "10.0.0.2".parse().unwrap(), 8080, 1234).unwrap();

        assert!(c.node_info(&id).is_some());
        assert!(c.remove_node(id));
        assert!(c.node_info(&id).is_none());
        assert!(!c.remove_node(id), "second removal returns false");
    }

    #[test]
    fn cannot_remove_self() {
        let c = test_control();
        assert!(!c.remove_node(c.identity));
    }
}
