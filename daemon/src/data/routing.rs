//! Data plane: smart inference routing.
//!
//! Implements model-affinity and load-balanced routing over the swarm.
//! The gateway forwards accepted requests to the selected node's LM
//! Studio REST API (`http://<ip>:1234/v1`).
//!
//! A node is a candidate for a model only when the model registry says that
//! node actually has the model, so a request can never fall through to
//! whatever model happens to be loaded elsewhere.

use crate::control::SwarmControl;
use crate::control::scheduler::{NodeCandidate, SchedulingEngine};
use crate::config::SchedulingProfile;
use crate::discovery::format_http_origin;
use crate::identity::NodeId;
use crate::link::{LinkQualityTier, RoutePreference};
use crate::registry::LoadState;
use anyhow::Result;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};

/// Port LM Studio's REST API listens on, on every node.
pub const LMS_PORT: u16 = 1234;

/// Routing mode selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutingMode {
    ModelAffinity,
    LoadBalanced,
}

/// Result of a routing decision.
pub struct RouteTarget {
    pub node_id: NodeId,
    pub inference_addr: String, // e.g. "http://10.0.0.5:1234" or "http://[fd00::1]:1234"
    /// Where the node's signed lifecycle API is reached (this node: loopback).
    pub api_addr: SocketAddr,
    /// Ordered backup inference origins (connection-phase failover only).
    pub backup_inference_addrs: Vec<String>,
    /// Ordered backup API socket addresses.
    pub backup_api_addrs: Vec<SocketAddr>,
    /// Primary selected endpoint for this route.
    pub selected_endpoint: Option<SocketAddr>,
    pub model: String,
    pub mode: RoutingMode,
    pub score: f64,
    pub reason: String,
}

/// Smart router implementation.
pub struct Router {
    swarm: Arc<SwarmControl>,
    scheduling: Arc<SchedulingEngine>,
    mode: RwLock<RoutingMode>,
}

impl Router {
    pub fn new(swarm: Arc<SwarmControl>, scheduling: Arc<SchedulingEngine>) -> Self {
        Self {
            swarm,
            scheduling,
            mode: RwLock::new(RoutingMode::ModelAffinity),
        }
    }

    pub fn set_mode(&self, mode: RoutingMode) {
        *self.mode.write().unwrap() = mode;
    }

    pub fn mode(&self) -> RoutingMode {
        *self.mode.read().unwrap()
    }

    /// Select the best node to serve `model`. `None` when no node the
    /// operator trusts has the model.
    pub async fn route(&self, model: &str) -> Result<Option<RouteTarget>> {
        let pref = match self.scheduling.profile() {
            SchedulingProfile::LowestLatency => RoutePreference::LowLatency,
            SchedulingProfile::PerformanceFirst => RoutePreference::HighThroughput,
            _ => RoutePreference::Balanced,
        };
        self.route_with_preference(model, pref).await
    }

    /// Select the best node and multi-path endpoints for `model` using an
    /// explicit route preference.
    pub async fn route_with_preference(
        &self,
        model: &str,
        pref: RoutePreference,
    ) -> Result<Option<RouteTarget>> {
        let mode = *self.mode.read().unwrap();
        let limit = self.scheduling.concurrency_limit();
        let mut candidates = self.candidate_nodes(model).await?;
        candidates.retain(|cand| limit == 0 || (cand.queue_depth as usize) < limit);
        if candidates.is_empty() {
            return Ok(None);
        }

        // For model-affinity, strongly prefer loaded models; both modes then
        // order by the scheduler's weighted score.
        let mut scored: Vec<(crate::control::scheduler::NodeScore, NodeCandidate)> = candidates
            .iter()
            .map(|cand| (self.scheduling.score(cand), cand.clone()))
            .collect();
        scored.sort_by(|a, b| {
            let loaded_first = match mode {
                RoutingMode::ModelAffinity => b.1.model_loaded.cmp(&a.1.model_loaded),
                RoutingMode::LoadBalanced => std::cmp::Ordering::Equal,
            };
            loaded_first.then_with(|| {
                b.0.score
                    .partial_cmp(&a.0.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        });

        let Some((score, cand)) = scored.into_iter().next() else {
            return Ok(None);
        };
        let Some(info) = self.swarm.node_info(&cand.node_id) else {
            return Ok(None);
        };
        let is_local = cand.node_id == self.swarm.identity();
        if is_local {
            let port = self.swarm.config().node.inference_port;
            let inference_port = if port == 0 { LMS_PORT } else { port };
            if info.api_port == 0 {
                return Ok(None);
            }
            let api_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), info.api_port);
            return Ok(Some(RouteTarget {
                node_id: cand.node_id,
                inference_addr: format_http_origin(IpAddr::V4(Ipv4Addr::LOCALHOST), inference_port),
                api_addr,
                backup_inference_addrs: Vec::new(),
                backup_api_addrs: Vec::new(),
                selected_endpoint: Some(api_addr),
                model: model.to_string(),
                mode,
                score: score.score,
                reason: score.reasons.join(", "),
            }));
        }

        let ordered_eps = self.swarm.select_endpoints_for(&cand.node_id, pref);
        let (primary_ip, primary_api_port, primary_inf_port, backups) =
            if let Some(first) = ordered_eps.first() {
                let inf = if first.inference_port == 0 {
                    if info.inference_port == 0 { LMS_PORT } else { info.inference_port }
                } else {
                    first.inference_port
                };
                let rest: Vec<(String, SocketAddr)> = ordered_eps
                    .iter()
                    .skip(1)
                    .map(|ep| {
                        let b_inf = if ep.inference_port == 0 { inf } else { ep.inference_port };
                        (format_http_origin(ep.address, b_inf), ep.socket_addr())
                    })
                    .collect();
                (first.address, first.api_port, inf, rest)
            } else {
                let inf = if info.inference_port == 0 { LMS_PORT } else { info.inference_port };
                (info.address, info.api_port, inf, Vec::new())
            };

        if primary_api_port == 0 {
            return Ok(None);
        }
        let api_addr = SocketAddr::new(primary_ip, primary_api_port);
        let backup_inference_addrs = backups.iter().map(|(u, _)| u.clone()).collect();
        let backup_api_addrs = backups.into_iter().map(|(_, sa)| sa).collect();
        Ok(Some(RouteTarget {
            node_id: cand.node_id,
            inference_addr: format_http_origin(primary_ip, primary_inf_port),
            api_addr,
            backup_inference_addrs,
            backup_api_addrs,
            selected_endpoint: Some(api_addr),
            model: model.to_string(),
            mode,
            score: score.score,
            reason: score.reasons.join(", "),
        }))
    }

    /// Nodes that hold `model`: this node plus trusted, healthy peers.
    async fn candidate_nodes(&self, model: &str) -> Result<Vec<NodeCandidate>> {
        let local_id = self.swarm.identity();
        let peers = self.swarm.schedulable_nodes();

        let (local_has, peer_has) = {
            let registry_arc = self.swarm.registry();
            let registry = registry_arc.read().unwrap();
            let local_has = registry.models_on_node(&local_id).iter().any(|m| m.id == model);
            let peer_has: Vec<bool> = peers
                .iter()
                .map(|p| registry.models_on_node(&p.node_id).iter().any(|m| m.id == model))
                .collect();
            (local_has, peer_has)
        };

        let mut out: Vec<NodeCandidate> = Vec::new();
        if local_has {
            out.push(self.build_local_candidate(model, local_id).await);
        }
        for (peer, has) in peers.into_iter().zip(peer_has) {
            if has {
                out.push(self.build_peer_candidate(model, &peer).await?);
            }
        }
        Ok(out)
    }

    fn queue_depth(&self, node_id: NodeId) -> u32 {
        self.swarm
            .vram_broker()
            .active_requests_on(node_id)
            .into_iter()
            .map(|(_, count)| count)
            .sum()
    }

    async fn build_local_candidate(&self, model: &str, node_id: NodeId) -> NodeCandidate {
        // Real telemetry, as refreshed by the hardware loop. Empty until the
        // first sample arrives.
        let hw = self
            .swarm
            .node_info(&node_id)
            .and_then(|n| n.hardware)
            .unwrap_or_default();
        let (vram_total, vram_used) = largest_gpu(&hw);
        let available = vram_total.saturating_sub(vram_used);

        let model_entry = self.swarm.registry().read().unwrap().get(model).cloned();
        let loaded = model_entry
            .as_ref()
            .is_some_and(|m| m.load_state == LoadState::Loaded);
        let model_mem = model_entry.as_ref().and_then(|m| m.memory_requirement_bytes);
        // The broker enforces the real margin before loading; this only ranks.
        let fits = model_mem.is_none_or(|m| m <= available);

        NodeCandidate {
            node_id,
            model_loaded: loaded,
            model_fits_vram: fits,
            vram_available_bytes: available,
            vram_total_bytes: vram_total,
            model_memory_bytes: model_mem,
            queue_depth: self.queue_depth(node_id),
            gpu_utilization: hw.gpus.first().and_then(|g| g.utilization_percent),
            cpu_utilization: hw.cpu_utilization_percent,
            gpu_temperature: hw.gpus.first().and_then(|g| g.temperature_c),
            historical_tokens_per_sec: model_entry.as_ref().and_then(|m| m.historical_tokens_per_sec),
            latency_ms: None,
            bandwidth_mbps: None,
            jitter_ms: None,
            packet_loss_ratio: None,
            link_quality_score: None,
            network_degraded: false,
            health_score: 1.0,
            manual_priority: self.scheduling.manual_priority(&node_id),
        }
    }

    async fn build_peer_candidate(&self, model: &str, peer: &crate::control::NodeInfo) -> Result<NodeCandidate> {
        let hw = peer.hardware.clone().unwrap_or_default();
        let (vram_total, vram_used) = largest_gpu(&hw);
        let available = vram_total.saturating_sub(vram_used);

        let model_entry = self.swarm.registry().read().unwrap().get(model).cloned();
        let loaded = model_entry
            .as_ref()
            .is_some_and(|m| m.host_node == Some(peer.node_id) && m.load_state == LoadState::Loaded);
        let model_mem = model_entry.as_ref().and_then(|m| m.memory_requirement_bytes);
        let fits = model_mem.is_none_or(|m| m <= available);

        let active_metrics = peer.active_link_metrics();
        let latency_ms = active_metrics
            .and_then(|m| m.rtt_ms)
            .or_else(|| peer.link.as_ref().map(|l| l.latency_ms));
        let bandwidth_mbps = active_metrics
            .and_then(|m| m.throughput_mbps)
            .or_else(|| peer.link.as_ref().map(|l| l.bandwidth_mbps).filter(|b| *b > 0.0));
        let jitter_ms = active_metrics
            .and_then(|m| m.jitter_ms)
            .or_else(|| peer.link.as_ref().and_then(|l| l.jitter_ms));
        let packet_loss_ratio = active_metrics
            .filter(|m| m.sample_count > 0)
            .map(|m| m.packet_loss_ratio)
            .or_else(|| peer.link.as_ref().and_then(|l| l.packet_loss_ratio));
        let link_quality_score = active_metrics
            .filter(|m| m.sample_count > 0)
            .map(|m| m.quality_score)
            .or_else(|| peer.link.as_ref().and_then(|l| l.quality_score));
        let network_degraded = active_metrics.is_some_and(|m| {
            m.sample_count > 0
                && (m.quality_tier == LinkQualityTier::Poor || m.packet_loss_ratio > 0.05)
        });

        Ok(NodeCandidate {
            node_id: peer.node_id,
            model_loaded: loaded,
            model_fits_vram: fits,
            vram_available_bytes: available,
            vram_total_bytes: vram_total,
            model_memory_bytes: model_mem,
            queue_depth: self.queue_depth(peer.node_id),
            gpu_utilization: hw.gpus.first().and_then(|g| g.utilization_percent),
            cpu_utilization: hw.cpu_utilization_percent,
            gpu_temperature: hw.gpus.first().and_then(|g| g.temperature_c),
            historical_tokens_per_sec: model_entry.as_ref().and_then(|m| m.historical_tokens_per_sec),
            latency_ms,
            bandwidth_mbps,
            jitter_ms,
            packet_loss_ratio,
            link_quality_score,
            network_degraded,
            health_score: peer.health_score,
            manual_priority: self.scheduling.manual_priority(&peer.node_id),
        })
    }
}

/// (total, used) of the card with the most free bytes, or (0, 0) without one.
/// The busiest equal-sized card is never chosen just for being listed first.
fn largest_gpu(hw: &crate::hardware::traits::HardwareSnapshot) -> (u64, u64) {
    hw.gpus
        .iter()
        .filter(|gpu| gpu.vram_total_bytes.is_some())
        .max_by_key(|g| g.vram_total_bytes.unwrap_or(0).saturating_sub(g.vram_used_bytes.unwrap_or(0)))
        .map(|g| (g.vram_total_bytes.unwrap_or(0), g.vram_used_bytes.unwrap_or(0)))
        .unwrap_or((0, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn largest_gpu_ignores_missing_values() {
        let mut hw = crate::hardware::traits::HardwareSnapshot::default();
        assert_eq!(largest_gpu(&hw), (0, 0));
        hw.gpus.push(crate::hardware::traits::GpuInfo::default());
        hw.gpus.push(crate::hardware::traits::GpuInfo {
            vram_total_bytes: Some(8),
            vram_used_bytes: Some(3),
            ..Default::default()
        });
        assert_eq!(largest_gpu(&hw), (8, 3));
    }

    #[test]
    fn the_freest_card_is_reported_not_the_first_equal_one() {
        // Two equal cards: the first is full, the second is nearly empty.
        let mut hw = crate::hardware::traits::HardwareSnapshot::default();
        for (index, used) in [(0u32, 8u64), (1, 1)] {
            hw.gpus.push(crate::hardware::traits::GpuInfo {
                index,
                vram_total_bytes: Some(8),
                vram_used_bytes: Some(used),
                ..Default::default()
            });
        }
        assert_eq!(largest_gpu(&hw), (8, 1));
    }

    fn swarm_with(inference_port: u16) -> (Arc<crate::control::SwarmControl>, Arc<crate::control::scheduler::SchedulingEngine>) {
        use crate::control::scheduler::SchedulingEngine;
        use crate::control::vram_broker::VramBroker;
        use crate::control::SwarmControl;
        use crate::registry::ModelRegistry;
        use crate::store::Store;
        let mut config = crate::config::Config::default();
        config.node.inference_port = inference_port;
        let scheduler = Arc::new(SchedulingEngine::new());
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("t.db")).unwrap());
        std::mem::forget(dir);
        let swarm = Arc::new(SwarmControl::new(
            config,
            NodeId::from_bytes([7u8; 32]),
            Arc::clone(&scheduler),
            Arc::new(VramBroker::new(Default::default())),
            store,
            Arc::new(std::sync::RwLock::new(ModelRegistry::new())),
        ));
        swarm.register_self("self".into(), "linux".into(), "x86_64".into(), 8080);
        (swarm, scheduler)
    }

    #[tokio::test]
    async fn local_queue_depth_and_inference_port_come_from_the_node() {
        let (swarm, scheduler) = swarm_with(2234);
        scheduler.set_concurrency_limit(1);
        let id = swarm.identity();
        let mut entry = crate::registry::ModelEntry::new("m".into(), "m".into());
        entry.host_node = Some(id);
        swarm.registry().write().unwrap().upsert(entry);
        let router = Router::new(Arc::clone(&swarm), Arc::clone(&scheduler));
        let open = router.build_local_candidate("m", id).await;
        assert_eq!(open.queue_depth, 0);
        assert!(open.latency_ms.is_none());
        let target = router.route("m").await.unwrap().unwrap();
        assert!(target.inference_addr.ends_with(":2234"), "{}", target.inference_addr);
        swarm.vram_broker().record_active_request(id, "m".into());
        assert_eq!(router.build_local_candidate("m", id).await.queue_depth, 1);
        assert!(router.route("m").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_peer_is_called_on_its_advertised_inference_port() {
        use crate::discovery::{DiscoveryEvent, PeerInfo};
        let (swarm, scheduler) = swarm_with(1234);
        let peer_id = NodeId::from_bytes([8u8; 32]);
        swarm.handle_discovery_event(DiscoveryEvent::PeerDiscovered(PeerInfo {
            node_id: peer_id,
            name: "peer".into(),
            address: "10.0.0.8".parse().unwrap(),
            api_port: 8080,
            models: vec!["remote".into()],
            gpu_vendor: None,
            vram_total_bytes: None,
            vram_used_bytes: None,
            rpc_port: 0,
            inference_port: 2234,
            sig: "remote-beacon".into(),
            last_seen: std::time::Instant::now(),
            source: crate::link::DiscoverySource::UdpBroadcast,
            interface: None,
            network_type: crate::discovery::NetworkType::Ethernet,
        }));
        swarm.set_trust(peer_id, crate::identity::TrustState::Trusted);
        swarm.set_connection_state(peer_id, crate::control::ConnectionState::Connected);
        let router = Router::new(swarm, scheduler);
        let target = router.route("remote").await.unwrap().expect("peer is under the limit");
        assert_eq!(target.inference_addr, "http://10.0.0.8:2234");
    }
}
