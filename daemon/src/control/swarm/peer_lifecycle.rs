//! Peer lifecycle: trust decisions, workload admission, heartbeats, quarantine, and removal.

use super::discovery_state::unix_now;
use super::types::{ConnectionState, NodeInfo, PeerAvailability};
use super::SwarmControl;
use crate::control::scheduler::SchedulingEngine;
use crate::control::vram_broker::VramBroker;
use crate::discovery::NetworkType;
use crate::hardware::traits::{GpuInfo, HardwareSnapshot};
use crate::identity::{NodeId, TrustState};
use crate::link::{EndpointTrust, LinkProbeResult};
use crate::registry::ModelRegistry;
use crate::store::Store;
use crate::telemetry::hardware_sample;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

impl SwarmControl {
    /// Mark whether a node is currently accepting new workloads.
    pub fn set_accepting_workloads(&self, node_id: NodeId, accepting: bool) -> bool {
        let settings = {
            let mut nodes = self.nodes.write().unwrap();
            let Some(n) = nodes.get_mut(&node_id) else {
                return false;
            };
            n.accepting_workloads = accepting;
            n.draining = !accepting;
            n.availability = Self::compute_availability(n);
            crate::store::NodeSettings {
                pinned_models: n.pinned_models.clone(),
                lock_loaded_model: n.lock_loaded_model,
                mcp_allowlist: n.mcp_allowlist.clone(),
                mcp_denylist: n.mcp_denylist.clone(),
                draining: n.draining,
                max_concurrency: n.max_concurrency,
            }
        };
        let _ = self.store.save_node_settings(&node_id, &settings);
        true
    }

    /// Toggle `draining` mode on a node: stops routing new tasks/stages immediately
    /// while letting active in-flight requests finish cleanly.
    pub fn set_draining(&self, node_id: NodeId, draining: bool) -> Option<bool> {
        let settings = {
            let mut nodes = self.nodes.write().unwrap();
            let n = nodes.get_mut(&node_id)?;
            n.draining = draining;
            n.accepting_workloads = !draining;
            n.availability = Self::compute_availability(n);
            crate::store::NodeSettings {
                pinned_models: n.pinned_models.clone(),
                lock_loaded_model: n.lock_loaded_model,
                mcp_allowlist: n.mcp_allowlist.clone(),
                mcp_denylist: n.mcp_denylist.clone(),
                draining: n.draining,
                max_concurrency: n.max_concurrency,
            }
        };
        if let Err(e) = self.store.save_node_settings(&node_id, &settings) {
            warn!(error = %e, "failed to persist node drain state");
        }
        Some(draining)
    }

    /// Update and persist per-node role tags, model pins/locks, and MCP allowlists/denylists.
    pub fn update_node_settings(
        &self,
        node_id: NodeId,
        roles: Option<Vec<String>>,
        settings: crate::store::NodeSettings,
    ) -> bool {
        let mut updated_roles = None;
        {
            let mut nodes = self.nodes.write().unwrap();
            let Some(n) = nodes.get_mut(&node_id) else {
                return false;
            };
            if let Some(ref r) = roles {
                let cleaned: Vec<String> = r
                    .iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                n.roles = cleaned.clone();
                updated_roles = Some(cleaned);
            }
            n.pinned_models = settings.pinned_models.clone();
            n.lock_loaded_model = settings.lock_loaded_model;
            n.mcp_allowlist = settings.mcp_allowlist.clone();
            n.mcp_denylist = settings.mcp_denylist.clone();
            n.draining = settings.draining;
            n.accepting_workloads = !settings.draining;
            n.max_concurrency = settings.max_concurrency;
            n.availability = Self::compute_availability(n);
        }
        self.vram_broker
            .set_node_locked(node_id, settings.lock_loaded_model);
        self.vram_broker
            .set_pinned_models(node_id, settings.pinned_models.clone());
        if let Some(r) = updated_roles
            && let Err(e) = self.store.set_node_roles(&node_id, &r)
        {
            warn!(error = %e, "failed to persist node roles");
        }
        if let Err(e) = self.store.save_node_settings(&node_id, &settings) {
            warn!(error = %e, "failed to persist node settings");
        }
        true
    }

    pub fn heartbeat(&self, node_id: NodeId) {
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            if n.suspended {
                return;
            }
            n.online = true;
            n.last_seen = Instant::now();
            n.last_heartbeat = Instant::now();
            let now = unix_now();
            n.last_seen_unix = now;
            n.last_heartbeat_unix = now;
            n.last_error.clear();
            n.consecutive_failures = 0;
            n.circuit_open = false;
            n.quarantined_until = None;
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
                            tailscale_ip: None,
                            tailscale_path: None,
                            tailscale_rtt_ms: None,
                            pinned_models: Vec::new(),
                            lock_loaded_model: false,
                            draining: false,
                            mcp_allowlist: Vec::new(),
                            mcp_denylist: Vec::new(),
                            max_concurrency: None,
                            last_model_swap: None,
                            circuit_open: false,
                            mcp_tools: Vec::new(),
                            is_coordinator: false,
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
                        None,
                    );
                }
            }
        } else if let Err(e) = self.store.clear_pinned_endpoint(&node_id) {
            warn!(error = %e, "failed to clear pinned peer address");
        }
        info!(node = %node_id, trust = ?trust, "peer trust updated");
    }

    /// Count a missed probe. One or two misses keep a connected peer healthy.
    /// The third moves it to `reconnecting` instead of removing it.
    pub fn note_probe_failure(&self, node_id: NodeId, message: &str) {
        let previous = self.connection_state(&node_id);
        let was_connected = previous == Some(ConnectionState::Connected);
        let was_reconnecting = previous == Some(ConnectionState::Reconnecting);
        self.record_failure(node_id);
        if !message.is_empty() {
            self.set_last_error(node_id, message);
        }
        let fails = self
            .node_info(&node_id)
            .map(|n| n.consecutive_failures)
            .unwrap_or(3);
        let state = if fails >= 3 || was_reconnecting {
            ConnectionState::Reconnecting
        } else if was_connected {
            ConnectionState::Connected
        } else {
            ConnectionState::Connecting
        };
        self.set_connection_state(node_id, state);
        warn!(node = %node_id, failures = fails, "heartbeat failed");
    }

    pub fn record_failure(&self, node_id: NodeId) {
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            n.consecutive_failures += 1;
            n.health_score = (n.health_score - 0.25).max(0.0);
            if n.consecutive_failures >= 3 && n.trust != TrustState::Revoked {
                n.circuit_open = true;
                n.quarantined_until = Some(Instant::now() + Duration::from_secs(60));
                warn!(node = %node_id, "node circuit breaker tripped after 3 consecutive failures");
            }
            n.availability = Self::compute_availability(n);
        }
    }

    pub fn record_recovery(&self, node_id: NodeId) {
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get_mut(&node_id) {
            n.consecutive_failures = 0;
            n.circuit_open = false;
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
    /// clean health, non-draining, closed circuit breaker, and `accepting_workloads == true`.
    pub fn execution_ready(&self, node_id: &NodeId) -> bool {
        if *node_id == self.identity {
            return self.node_info(node_id).is_some_and(|n| {
                n.online && !n.suspended && !n.draining && !n.circuit_open && n.accepting_workloads
            });
        }
        self.node_info(node_id).is_some_and(|n| Self::ready(&n))
    }

    fn ready(n: &NodeInfo) -> bool {
        n.connection_state == ConnectionState::Connected
            && !n.suspended
            && !n.draining
            && !n.circuit_open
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
            if status.tailscale_ip.is_some() {
                n.tailscale_ip = status.tailscale_ip.clone();
            }
            if status.draining {
                n.draining = true;
                n.accepting_workloads = false;
            }
            n.lock_loaded_model = status.lock_loaded_model;
            if !status.pinned_models.is_empty() {
                n.pinned_models = status.pinned_models.clone();
            }
            if !status.roles.is_empty() {
                n.roles = status.roles.clone();
            }
            n.is_coordinator = status.is_coordinator;
            if !status.mcp_tools.is_empty() {
                n.mcp_tools = status.mcp_tools.clone();
            }
            n.availability = Self::compute_availability(n);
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
        match state {
            ConnectionState::Reconnecting => self.arm_reconnect(node_id),
            ConnectionState::Connected
            | ConnectionState::Disconnected
            | ConnectionState::Unavailable
            | ConnectionState::Unknown => self.clear_reconnect(node_id),
            ConnectionState::Connecting => {}
        }
        if let Some((hw, link)) = publish {
            self.telemetry.publish(hardware_sample(node_id, hw, link.as_ref()));
        }
    }

    /// Remember a MagicDNS (or other) hostname on an endpoint that is already stored.
    pub fn annotate_endpoint_host(&self, node_id: NodeId, address: IpAddr, api_port: u16, host: &str) {
        {
            let mut nodes = self.nodes.write().unwrap();
            if let Some(node) = nodes.get_mut(&node_id)
                && let Some(ep) = node
                    .endpoints
                    .iter_mut()
                    .find(|ep| ep.address == address && ep.api_port == api_port)
            {
                ep.host_label = Some(host.to_string());
            }
        }
        let _ = self.store.set_endpoint_host_label(&node_id, address, api_port, host);
    }

    /// Record one more resolved address for a peer without creating a second node.
    pub fn note_resolved_endpoint(&self, node_id: NodeId, address: IpAddr, api_port: u16, host: &str) {
        if address.is_unspecified() || api_port == 0 {
            return;
        }
        let mut persist = false;
        {
            let mut nodes = self.nodes.write().unwrap();
            let Some(node) = nodes.get_mut(&node_id) else {
                return;
            };
            let sa = SocketAddr::new(address, api_port);
            if let Some(ep) = node.endpoints.iter_mut().find(|ep| ep.socket_addr() == sa) {
                if ep.host_label.is_none() {
                    ep.host_label = Some(host.to_string());
                    persist = true;
                }
            } else {
                let mut ep = crate::link::PeerEndpoint::new(
                    address,
                    api_port,
                    node.inference_port,
                    node.rpc_port,
                    None,
                    crate::discovery::NetworkType::Unknown,
                    crate::link::DiscoverySource::Manual,
                    crate::link::EndpointTrust::Candidate,
                );
                ep.host_label = Some(host.to_string());
                node.endpoints.push(ep);
                persist = true;
            }
        }
        if persist {
            let info = self.node_info(&node_id);
            let inference_port = info.as_ref().map(|n| n.inference_port).unwrap_or(0);
            let rpc_port = info.as_ref().map(|n| n.rpc_port).unwrap_or(0);
            let _ = self.store.upsert_peer_endpoint(
                &node_id,
                address,
                api_port,
                inference_port,
                rpc_port,
                None,
                crate::discovery::NetworkType::Unknown,
                false,
                Some(host),
            );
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

    /// Update a peer's Tailscale connection path (`direct`, `relay`, `unknown`)
    /// and fallback latency metadata without overriding existing valid RTT if
    /// the new reading is `None`.
    pub fn update_tailscale_link_meta(&self, node_id: NodeId, path: String, rtt_ms: Option<f64>) {
        if node_id == self.identity {
            return;
        }
        let mut nodes = self.nodes.write().unwrap();
        if let Some(node) = nodes.get_mut(&node_id) {
            node.tailscale_path = Some(path);
            if let Some(rtt) = rtt_ms
                && rtt.is_finite()
                && rtt >= 0.0
            {
                node.tailscale_rtt_ms = Some(rtt);
            }
        }
    }

    /// Update Tailscale connection path and fallback RTT by matching a peer's IP
    /// across primary address, Tailscale IP, or known endpoints.
    pub fn update_tailscale_link_meta_by_ip(&self, ip: IpAddr, path: String, rtt_ms: Option<f64>) {
        let ip_str = ip.to_string();
        let mut nodes = self.nodes.write().unwrap();
        for node in nodes.values_mut() {
            if node.node_id == self.identity {
                continue;
            }
            let matches = node.address == ip
                || node.tailscale_ip.as_deref() == Some(ip_str.as_str())
                || node.endpoints.iter().any(|ep| ep.address == ip);
            if matches {
                node.tailscale_path = Some(path.clone());
                if let Some(rtt) = rtt_ms
                    && rtt.is_finite()
                    && rtt >= 0.0
                {
                    node.tailscale_rtt_ms = Some(rtt);
                }
            }
        }
    }
}

