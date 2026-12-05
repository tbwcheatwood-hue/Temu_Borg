//! Heartbeat monitor: concurrently probes peer endpoints over their signed
//! node-to-node API to track multi-path reachability, RTT, and link quality.
//!
//! Discovery beacons tell us a peer exists; the heartbeat monitor tells us
//! which endpoints are reachable right now, verifies candidate paths for
//! trusted peers, triggers periodic TCP link probes, and drives failover
//! without dropping active peers on transient packet loss.

use crate::control::swarm_broker::{BrokerError, NodeClient};
use crate::control::{ConnectionState, SwarmControl};
use crate::discovery::{classify_remote_ip, enumerate_interfaces};
use crate::identity::NodeId;
use crate::link::{DiscoverySource, EndpointTrust, LinkProbeResult, PeerEndpoint, TcpLinkProber};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::debug;

fn default_link_probe_interval_secs() -> u64 {
    60
}
fn default_max_concurrent_probes() -> usize {
    16
}
fn default_true() -> bool {
    true
}

/// Configuration for the heartbeat monitor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatConfig {
    pub interval_secs: u64,
    pub timeout_ms: u64,
    #[serde(default = "default_link_probe_interval_secs")]
    pub link_probe_interval_secs: u64,
    #[serde(default = "default_max_concurrent_probes")]
    pub max_concurrent_probes: usize,
    #[serde(default = "default_true")]
    pub auto_verify_candidates: bool,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            interval_secs: 15,
            timeout_ms: 3000,
            link_probe_interval_secs: default_link_probe_interval_secs(),
            max_concurrent_probes: default_max_concurrent_probes(),
            auto_verify_candidates: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeResult {
    Ok,
    Rejected,
    Failed,
}

/// Background task that concurrently probes peers and their multi-path endpoints.
pub struct HeartbeatMonitor {
    swarm: Arc<SwarmControl>,
    node_client: Arc<NodeClient>,
    config: HeartbeatConfig,
}

impl HeartbeatMonitor {
    pub fn new(swarm: Arc<SwarmControl>, node_client: Arc<NodeClient>, config: HeartbeatConfig) -> Self {
        Self { swarm, node_client, config }
    }

    pub async fn tick(&self) {
        self.swarm.prune_stale_endpoints();
        let peers: Vec<crate::control::NodeInfo> = self
            .swarm
            .all_nodes()
            .into_iter()
            .filter(|n| {
                n.node_id != self.swarm.identity()
                    && n.api_port != 0
                    && !n.suspended
                    && n.connection_state != ConnectionState::Reconnecting
                    && n.trust != crate::identity::TrustState::Revoked
            })
            .collect();

        if peers.is_empty() {
            return;
        }

        let max_conc = self.config.max_concurrent_probes.max(1);
        let sem = Arc::new(Semaphore::new(max_conc));
        let mut join_set = JoinSet::new();
        for peer in peers {
            let permit = sem.clone().acquire_owned().await;
            let swarm = Arc::clone(&self.swarm);
            let client = Arc::clone(&self.node_client);
            let cfg = self.config.clone();
            join_set.spawn(async move {
                let _permit = permit;
                let _ = probe_peer_with_config(swarm.as_ref(), client.as_ref(), &peer, &cfg).await;
            });
        }
        while join_set.join_next().await.is_some() {}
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

    /// Probe reconnecting peers on their own backoff, across every stored address.
    pub async fn run_reconnect(self: Arc<Self>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        let mut tick_timer = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                biased;
                result = shutdown.changed() => {
                    if result.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                _ = tick_timer.tick() => self.reconnect_due().await,
            }
        }
    }

    async fn reconnect_due(&self) {
        let due = self.swarm.due_reconnects();
        for node_id in due {
            self.resolve_saved_hosts(node_id).await;
            let Some(peer) = self.swarm.node_info(&node_id) else {
                self.swarm.clear_reconnect(node_id);
                continue;
            };
            if peer.node_id == self.swarm.identity() || peer.suspended || peer.trust == crate::identity::TrustState::Revoked
            {
                continue;
            }
            match probe_peer_with_config(self.swarm.as_ref(), self.node_client.as_ref(), &peer, &self.config).await {
                ProbeResult::Ok => {}
                ProbeResult::Rejected => {}
                ProbeResult::Failed => self.swarm.bump_reconnect(node_id),
            }
        }
    }

    async fn resolve_saved_hosts(&self, node_id: NodeId) {
        let Some(peer) = self.swarm.node_info(&node_id) else {
            return;
        };
        let labels: Vec<(String, u16)> = peer
            .endpoints
            .iter()
            .filter_map(|ep| ep.host_label.clone().map(|host| (host, ep.api_port)))
            .collect();
        for (host, port) in labels {
            let looked_up = tokio::time::timeout(
                Duration::from_secs(2),
                tokio::net::lookup_host((host.as_str(), port)),
            )
            .await;
            let Ok(Ok(addrs)) = looked_up else {
                continue;
            };
            for addr in addrs {
                if addr.ip().is_unspecified() || addr.ip().is_multicast() {
                    continue;
                }
                self.swarm.note_resolved_endpoint(node_id, addr.ip(), addr.port(), &host);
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
    let cfg = HeartbeatConfig {
        timeout_ms: swarm.config().discovery.probe_timeout_ms,
        link_probe_interval_secs: swarm.config().discovery.link_probe_interval_secs,
        auto_verify_candidates: false,
        ..Default::default()
    };
    probe_peer_with_config(swarm, client, peer, &cfg).await
}

pub(crate) async fn probe_peer_with_config(
    swarm: &SwarmControl,
    client: &NodeClient,
    peer: &crate::control::NodeInfo,
    cfg: &HeartbeatConfig,
) -> ProbeResult {
    if peer.suspended || peer.api_port == 0 {
        return ProbeResult::Failed;
    }

    let now = Instant::now();
    let routable = SwarmControl::is_routable_trust(peer.trust);

    // Collect verified endpoints (or fallback to primary address).
    let probe_all = peer.connection_state == ConnectionState::Reconnecting;
    let mut verified_endpoints: Vec<PeerEndpoint> = peer
        .endpoints
        .iter()
        .filter(|ep| {
            ep.api_port != 0
                && !ep.address.is_unspecified()
                && (probe_all || ep.trust == EndpointTrust::Verified)
        })
        .cloned()
        .collect();
    if verified_endpoints.is_empty() && !peer.address.is_unspecified() {
        verified_endpoints.push(PeerEndpoint::new(
            peer.address,
            peer.api_port,
            peer.inference_port,
            peer.rpc_port,
            None,
            Default::default(),
            DiscoverySource::Manual,
            if routable {
                EndpointTrust::Verified
            } else {
                EndpointTrust::Candidate
            },
        ));
    }

    let mut any_ok = false;
    let mut any_rejected = false;
    let mut last_rejection = String::new();
    let mut last_failure = String::new();
    let active_sa = peer.active_endpoint;

    // First probe the active endpoint, then non-active verified endpoints not in backoff.
    verified_endpoints.sort_by_key(|ep| Some(ep.socket_addr()) != active_sa);

    for ep in &verified_endpoints {
        let sa = ep.socket_addr();
        let is_active = Some(sa) == active_sa;
        // Skip backed-off backup endpoints while the active route is healthy.
        if !is_active && any_ok && ep.in_backoff(now) {
            continue;
        }
        let started = Instant::now();
        if routable {
            match client.status(sa).await {
                Ok(status) if status.node_id == peer.node_id.to_hex() => {
                    let rtt_ms = started.elapsed().as_secs_f32() * 1000.0;
                    swarm.apply_remote_status(peer.node_id, &status);
                    swarm.record_endpoint_observation(
                        peer.node_id,
                        sa,
                        true,
                        Some(rtt_ms),
                        None,
                        Some(rtt_ms),
                        None,
                        None,
                    );
                    any_ok = true;
                    debug!(node = %peer.node_id, endpoint = %sa, rtt_ms, "heartbeat ok");
                }
                Ok(_) => {
                    let msg = "status node id did not match this peer".to_string();
                    swarm.record_endpoint_observation(
                        peer.node_id,
                        sa,
                        false,
                        None,
                        None,
                        None,
                        None,
                        Some(msg.clone()),
                    );
                    any_rejected = true;
                    last_rejection = msg;
                }
                Err(BrokerError::Rejected(message)) => {
                    swarm.note_reciprocal_trust(peer.node_id, false);
                    swarm.record_endpoint_observation(
                        peer.node_id,
                        sa,
                        false,
                        None,
                        None,
                        None,
                        None,
                        Some(message.clone()),
                    );
                    any_rejected = true;
                    last_rejection = message;
                }
                Err(error) => {
                    let msg = error.to_string();
                    swarm.record_endpoint_observation(
                        peer.node_id,
                        sa,
                        false,
                        None,
                        None,
                        None,
                        None,
                        Some(msg.clone()),
                    );
                    last_failure = msg;
                }
            }
        } else {
            match client.identity_beacon(sa).await {
                Ok(beacon) if beacon.within_bounds() && beacon.verify() && beacon.node_id == peer.node_id.to_hex() => {
                    let rtt_ms = started.elapsed().as_secs_f32() * 1000.0;
                    swarm.record_endpoint_observation(
                        peer.node_id,
                        sa,
                        true,
                        Some(rtt_ms),
                        None,
                        Some(rtt_ms),
                        None,
                        None,
                    );
                    any_ok = true;
                    debug!(node = %peer.node_id, endpoint = %sa, rtt_ms, "identity probe ok");
                }
                Ok(_) => {
                    let msg = "identity beacon did not match this peer".to_string();
                    any_rejected = true;
                    last_rejection = msg;
                }
                Err(error) => {
                    last_failure = error.to_string();
                }
            }
        }
    }

    // For trusted/paired peers, verify any newly discovered candidate endpoints
    // (e.g. second adapter or DHCP renewal) via signed `/api/node/status`.
    if routable && cfg.auto_verify_candidates {
        let candidates: Vec<PeerEndpoint> = peer
            .endpoints
            .iter()
            .filter(|ep| {
                ep.trust == EndpointTrust::Candidate
                    && ep.api_port != 0
                    && !ep.address.is_unspecified()
                    && !ep.in_backoff(now)
            })
            .cloned()
            .collect();
        if !candidates.is_empty() {
            let local_ifaces = enumerate_interfaces();
            for cand in candidates {
                let sa = cand.socket_addr();
                let started = Instant::now();
                match client.status(sa).await {
                    Ok(status) if status.node_id == peer.node_id.to_hex() => {
                        let rtt_ms = started.elapsed().as_secs_f32() * 1000.0;
                        let (iface, net_type) = if cand.interface.is_some() {
                            (cand.interface.clone(), cand.network_type)
                        } else {
                            classify_remote_ip(cand.address, &local_ifaces)
                        };
                        swarm.register_verified_endpoint(
                            peer.node_id,
                            cand.address,
                            cand.api_port,
                            cand.inference_port,
                            cand.rpc_port,
                            iface,
                            net_type,
                            cand.source,
                        );
                        swarm.apply_remote_status(peer.node_id, &status);
                        swarm.record_endpoint_observation(
                            peer.node_id,
                            sa,
                            true,
                            Some(rtt_ms),
                            None,
                            Some(rtt_ms),
                            None,
                            None,
                        );
                        any_ok = true;
                        debug!(node = %peer.node_id, endpoint = %sa, "verified candidate endpoint via signed status");
                    }
                    Ok(_) => {
                        swarm.record_endpoint_observation(
                            peer.node_id,
                            sa,
                            false,
                            None,
                            None,
                            None,
                            None,
                            Some("candidate endpoint returned mismatched node_id".into()),
                        );
                    }
                    Err(e) => {
                        swarm.record_endpoint_observation(
                            peer.node_id,
                            sa,
                            false,
                            None,
                            None,
                            None,
                            None,
                            Some(e.to_string()),
                        );
                    }
                }
            }
        }
    }

    if any_ok {
        mark_up(swarm, peer.node_id);
        if routable {
            swarm.note_reciprocal_trust(peer.node_id, true);
        }
        maybe_schedule_link_probe(swarm, peer.node_id, cfg).await;
        ProbeResult::Ok
    } else if any_rejected {
        mark_rejected(swarm, peer.node_id, &last_rejection);
        ProbeResult::Rejected
    } else {
        mark_down(swarm, peer.node_id, &last_failure);
        ProbeResult::Failed
    }
}

async fn maybe_schedule_link_probe(swarm: &SwarmControl, node_id: NodeId, cfg: &HeartbeatConfig) {
    let Some(info) = swarm.node_info(&node_id) else {
        return;
    };
    let Some(active_sa) = info.active_endpoint else {
        return;
    };
    let probe_interval = Duration::from_secs(cfg.link_probe_interval_secs.max(10));
    let needs_probe = info
        .endpoints
        .iter()
        .find(|e| e.socket_addr() == active_sa)
        .is_some_and(|e| {
            e.last_bandwidth_probe
                .is_none_or(|at| at.elapsed() >= probe_interval)
        });
    if !needs_probe {
        return;
    }

    let timeout = Duration::from_millis(cfg.timeout_ms.max(500));
    let result: Result<LinkProbeResult, _> = tokio::task::spawn_blocking(move || {
        TcpLinkProber::new(timeout).probe_blocking(node_id, active_sa)
    })
    .await;
    if let Ok(probe_res) = result {
        swarm.record_endpoint_probe(node_id, active_sa, probe_res);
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
    swarm.note_probe_failure(node_id, message);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::scheduler::SchedulingEngine;
    use crate::control::vram_broker::VramBroker;
    use crate::control::SwarmControl;
    use crate::discovery::NetworkType;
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
        assert_eq!(cfg.max_concurrent_probes, 16);
        assert!(cfg.auto_verify_candidates);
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
            HeartbeatConfig {
                interval_secs: 1,
                timeout_ms: 1000,
                ..Default::default()
            },
        );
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
                source: DiscoverySource::UdpBroadcast,
                interface: None,
                network_type: NetworkType::Ethernet,
            },
        ));
        assert_eq!(
            swarm.connection_state(&id),
            Some(ConnectionState::Connecting)
        );
    }
}
