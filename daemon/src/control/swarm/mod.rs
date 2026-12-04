//! Control plane: swarm registration, multi-path endpoints, heartbeats, trust,
//! and node health.

mod discovery_state;
mod peer_lifecycle;
pub mod types;

#[cfg(test)]
mod tests;

pub use types::{ConnectionState, NodeInfo, PeerAvailability};

use crate::config::Config;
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

}
