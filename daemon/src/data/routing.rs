//! Data plane: smart inference routing.
//!
//! Implements model-affinity and load-balanced routing over the swarm.
//! The gateway forwards accepted requests to the selected peer node's LM
//! Studio REST API (`http://<ip>:1234/v1`).

use crate::control::SwarmControl;
use crate::control::scheduler::{NodeCandidate, SchedulingEngine};
use crate::identity::NodeId;
use crate::lms::{InferenceRequest, LmsAdapter, LmsResult};
use crate::registry::ModelEntry;
use anyhow::Result;
use axum::extract::State;
use axum::http::StatusCode;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::RwLock;

/// Routing mode selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutingMode {
    ModelAffinity,
    LoadBalanced,
}

/// Result of a routing decision.
pub struct RouteTarget {
    pub node_id: NodeId,
    pub inference_addr: String, // e.g. "http://10.0.0.5:1234"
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

    /// Select the best node to serve `model` for `request`.
    pub async fn route(&self, model: &str) -> Result<Option<RouteTarget>> {
        let mode = *self.mode.read().unwrap();
        let candidates = self.candidate_nodes(model).await?;
        if candidates.is_empty() {
            return Ok(None);
        }

        // Build scored candidates.
        let mut scored: Vec<(crate::control::scheduler::NodeScore, NodeCandidate)> = Vec::new();
        for cand in &candidates {
            let score = self.scheduling.score(cand);
            scored.push((score, cand.clone()));
        }

        // For model-affinity, strongly prefer loaded models.
        let best = match mode {
            RoutingMode::ModelAffinity => {
                scored.sort_by(|a, b| {
                    // loaded first, then score
                    let a_loaded = a.1.model_loaded;
                    let b_loaded = b.1.model_loaded;
                    b_loaded.cmp(&a_loaded).then_with(|| {
                        b.0.score
                            .partial_cmp(&a.0.score)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                });
                scored.into_iter().next()
            }
            RoutingMode::LoadBalanced => {
                scored.sort_by(|a, b| {
                    b.0.score
                        .partial_cmp(&a.0.score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                scored.into_iter().next()
            }
        };

        match best {
            Some((score, cand)) => {
                let node_info = self.swarm.node_info(&cand.node_id);
                // Peers expose LM Studio on port 1234; the swarm listen port is 9100.
                let ip = node_info
                    .as_ref()
                    .map(|n| n.listen_addr.ip().to_string())
                    .unwrap_or_else(|| "127.0.0.1".to_string());
                let inference_addr = format!("http://{ip}:1234");
                Ok(Some(RouteTarget {
                    node_id: cand.node_id,
                    inference_addr,
                    model: model.to_string(),
                    mode,
                    score: score.score,
                    reason: score.reasons.join(", "),
                }))
            }
            None => Ok(None),
        }
    }

    /// Gather candidate nodes that can serve `model`, including local node.
    async fn candidate_nodes(&self, model: &str) -> Result<Vec<NodeCandidate>> {
        let mut out: Vec<NodeCandidate> = Vec::new();
        let local_id = self.swarm.identity();

        // Local node candidate.
        let local = self.build_local_candidate(model, local_id).await?;
        out.push(local);

        // Remote schedulable peers.
        for peer in self.swarm.schedulable_nodes() {
            let cand = self.build_peer_candidate(model, &peer).await?;
            out.push(cand);
        }

        Ok(out)
    }

    async fn build_local_candidate(&self, model: &str, node_id: NodeId) -> Result<NodeCandidate> {
        // Local hardware + model state from registry.
        let hw = self.local_hardware_snapshot().await;
        let vram_total = hw
            .gpus
            .iter()
            .map(|g| g.vram_total_bytes.unwrap_or(0))
            .max()
            .unwrap_or(0);
        let vram_used = hw
            .gpus
            .iter()
            .map(|g| g.vram_used_bytes.unwrap_or(0))
            .max()
            .unwrap_or(0);
        let available = vram_total.saturating_sub(vram_used);

        let model_entry = self
            .swarm
            .registry()
            .read()
            .unwrap()
            .get(model)
            .cloned();
        let loaded = model_entry
            .as_ref()
            .map_or(false, |m| m.load_state == crate::registry::LoadState::Loaded);
        let model_mem = model_entry
            .as_ref()
            .and_then(|m| m.memory_requirement_bytes);
        let fits = model_mem.map_or(true, |m| m <= available.saturating_add(0));

        Ok(NodeCandidate {
            node_id,
            model_loaded: loaded,
            model_fits_vram: fits,
            vram_available_bytes: available,
            vram_total_bytes: vram_total,
            model_memory_bytes: model_mem,
            queue_depth: 0, // local queue not yet tracked
            gpu_utilization: hw.gpus.first().and_then(|g| g.utilization_percent),
            cpu_utilization: hw.cpu_utilization_percent,
            gpu_temperature: hw.gpus.first().and_then(|g| g.temperature_c),
            historical_tokens_per_sec: model_entry.as_ref().and_then(|m| m.historical_tokens_per_sec),
            latency_ms: Some(0.0),
            bandwidth_mbps: None,
            health_score: 1.0,
            manual_priority: self.scheduling.manual_priority(&node_id),
        })
    }

    async fn build_peer_candidate(
        &self,
        model: &str,
        peer: &crate::control::NodeInfo,
    ) -> Result<NodeCandidate> {
        let hw = peer.hardware.clone().unwrap_or_default();
        let vram_total = hw
            .gpus
            .iter()
            .map(|g| g.vram_total_bytes.unwrap_or(0))
            .max()
            .unwrap_or(0);
        let vram_used = hw
            .gpus
            .iter()
            .map(|g| g.vram_used_bytes.unwrap_or(0))
            .max()
            .unwrap_or(0);
        let available = vram_total.saturating_sub(vram_used);

        // Check if peer has the model loaded via registry (reported by peer telemetry).
        let model_entry = self
            .swarm
            .registry()
            .read()
            .unwrap()
            .get(model)
            .cloned();
        let loaded = model_entry
            .as_ref()
            .and_then(|m| m.host_node)
            .map_or(false, |h| h == peer.node_id)
            && model_entry
                .as_ref()
                .map_or(false, |m| m.load_state == crate::registry::LoadState::Loaded);
        let model_mem = model_entry.as_ref().and_then(|m| m.memory_requirement_bytes);
        let fits = model_mem.map_or(true, |m| m <= available);

        Ok(NodeCandidate {
            node_id: peer.node_id,
            model_loaded: loaded,
            model_fits_vram: fits,
            vram_available_bytes: available,
            vram_total_bytes: vram_total,
            model_memory_bytes: model_mem,
            queue_depth: 0, // peer queue depth tracked via telemetry (Phase 3+)
            gpu_utilization: hw.gpus.first().and_then(|g| g.utilization_percent),
            cpu_utilization: hw.cpu_utilization_percent,
            gpu_temperature: hw.gpus.first().and_then(|g| g.temperature_c),
            historical_tokens_per_sec: model_entry.as_ref().and_then(|m| m.historical_tokens_per_sec),
            latency_ms: peer.link.as_ref().map(|l| l.latency_ms),
            bandwidth_mbps: peer.link.as_ref().map(|l| l.bandwidth_mbps),
            health_score: peer.health_score,
            manual_priority: self.scheduling.manual_priority(&peer.node_id),
        })
    }

    async fn local_hardware_snapshot(&self) -> crate::hardware::traits::HardwareSnapshot {
        crate::hardware::traits::HardwareSnapshot::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Routing tests require a full SwarmControl; covered by integration tests.
}
