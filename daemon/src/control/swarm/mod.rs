//! Control plane: swarm registration, multi-path endpoints, heartbeats, trust,
//! and node health.

mod discovery_state;
mod peer_lifecycle;
mod reconnect;
pub mod types;

pub use reconnect::{reconnect_base_ms, reconnect_delay};

#[cfg(test)]
mod tests;

pub use types::{ConnectionState, NodeInfo, PeerAvailability};

use crate::config::Config;
use crate::control::role::{NodeMode, NodeRoleHandle, RolePeer};
use crate::control::scheduler::SchedulingEngine;
use crate::control::vram_broker::VramBroker;
use crate::discovery::{DiscoveryDiagnostics, NetworkType, SubnetFilter};
use crate::identity::{NodeId, TrustState};
use crate::link::{DiscoverySource, EndpointTrust, PeerEndpoint, RouteSelectionPolicy};
use crate::registry::ModelRegistry;
use crate::store::Store;
use crate::telemetry::TelemetryHub;
use discovery_state::{host_name, unix_now};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tracing::warn;

/// Control plane: tracks swarm membership, multi-path endpoints, health, trust,
/// and delegates scheduling and VRAM to collaborating engines.
pub struct SwarmControl {
    pub(super) config: Config,
    pub(super) identity: NodeId,
    pub(super) nodes: RwLock<HashMap<NodeId, NodeInfo>>,
    pub(super) scheduler: Arc<SchedulingEngine>,
    pub(super) vram_broker: Arc<VramBroker>,
    pub(super) store: Arc<Store>,
    pub(super) registry: Arc<RwLock<ModelRegistry>>,
    pub(super) telemetry: Arc<TelemetryHub>,
    /// Beacon signatures already accepted in this process, so a replay cannot
    /// be applied a second time.
    pub(super) seen_beacons: Mutex<HashMap<String, Instant>>,
    pub(super) route_policy: RouteSelectionPolicy,
    pub(super) subnet_filter: SubnetFilter,
    pub(super) diagnostics: Arc<RwLock<DiscoveryDiagnostics>>,
    /// Per-peer backoff for peers in `ConnectionState::Reconnecting`.
    reconnect: Mutex<HashMap<NodeId, reconnect::ReconnectSlot>>,
    /// Live coordinator/worker role. Clones share one watch channel.
    role: NodeRoleHandle,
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
        let role = NodeRoleHandle::new(
            NodeMode::parse(&config.node.mode).unwrap_or_default(),
            config.config_path.clone(),
        );
        vram_broker.set_vram_floor(
            config.scheduling.vram_floor_percent,
            config.scheduling.vram_floor_min_mb,
        );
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
            reconnect: Mutex::new(HashMap::new()),
            role,
        };
        control.restore_pins();
        control.restore_known_peers();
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

    pub fn telemetry(&self) -> Arc<TelemetryHub> {
        Arc::clone(&self.telemetry)
    }

    pub fn identity(&self) -> NodeId {
        self.identity
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn role(&self) -> &NodeRoleHandle {
        &self.role
    }

    pub fn is_coordinator(&self) -> bool {
        self.role.is_coordinator()
    }

    /// Apply a live role change and make the self `NodeInfo` match at once.
    pub fn set_role(&self, mode: NodeMode) {
        self.role.set_runtime(mode);
        if let Some(node) = self.nodes.write().unwrap().get_mut(&self.identity) {
            node.is_coordinator = mode == NodeMode::Coordinator;
        }
    }

    /// Online peers that already act as coordinators, self excluded.
    pub fn active_coordinators(&self) -> Vec<RolePeer> {
        self.all_nodes()
            .into_iter()
            .filter(|node| {
                node.node_id != self.identity && node.is_coordinator && node.online && !node.suspended
            })
            .map(|node| RolePeer {
                node_id: node.node_id.to_hex(),
                name: node.name,
                hostname: node.hostname,
                tailscale_ip: node.tailscale_ip,
            })
            .collect()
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
        let tailscale_ip = crate::discovery::tailscale::detect_local_tailscale_ip();
        let persisted_roles = self.store.node_roles(&self.identity).unwrap_or_default();
        let persisted_settings = self.store.get_node_settings(&self.identity).unwrap_or_default();
        self.vram_broker
            .set_node_locked(self.identity, persisted_settings.lock_loaded_model);
        self.vram_broker
            .set_pinned_models(self.identity, persisted_settings.pinned_models.clone());
        let draining = persisted_settings.draining;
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
                roles: persisted_roles,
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
                availability: if draining {
                    PeerAvailability::NotAcceptingWorkloads
                } else {
                    PeerAvailability::Healthy
                },
                accepting_workloads: !draining,
                tailscale_ip,
                tailscale_path: None,
                tailscale_rtt_ms: None,
                pinned_models: persisted_settings.pinned_models,
                lock_loaded_model: persisted_settings.lock_loaded_model,
                draining,
                mcp_allowlist: persisted_settings.mcp_allowlist,
                mcp_denylist: persisted_settings.mcp_denylist,
                max_concurrency: persisted_settings.max_concurrency,
                last_model_swap: None,
                circuit_open: false,
                mcp_tools: Vec::new(),
                is_coordinator: self.role.is_coordinator(),
            },
        );
        drop(nodes);
        if let Err(e) = self.store.upsert_node(&self.identity, &name, &os, &arch, TrustState::Trusted) {
            warn!(error = %e, "failed to persist self registration");
        }
    }

    pub fn set_local_tailscale_ip(&self, ip: String) {
        let mut nodes = self.nodes.write().unwrap();
        if let Some(node) = nodes.get_mut(&self.identity) {
            node.tailscale_ip = Some(ip);
        }
    }

}
