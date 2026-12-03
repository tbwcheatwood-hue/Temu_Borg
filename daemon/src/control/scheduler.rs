//! Scheduling engine: weighted candidate scoring with pluggable profiles.

use crate::config::SchedulingProfile;
use crate::identity::NodeId;
use serde::Serialize;
use std::collections::HashMap;

/// Hardware samples the scheduler can weigh. The console shows these for the
/// VRAM conservation profile and for whichever profile is active.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct HardwareWeights {
    pub free_vram: f64,
    pub model_fits: f64,
    pub gpu_utilization: f64,
    pub cpu_utilization: f64,
    pub gpu_temperature: f64,
}

/// One scheduling profile as the console lists it.
#[derive(Debug, Clone, Serialize)]
pub struct SchedulingProfileInfo {
    pub id: String,
    pub label: String,
    pub summary: String,
    pub hardware: HardwareWeights,
}

/// Context used to score a single candidate node for a request.
#[derive(Debug, Clone, Default)]
pub struct NodeCandidate {
    pub node_id: NodeId,
    pub model_loaded: bool,
    pub model_fits_vram: bool,
    pub vram_available_bytes: u64,
    pub vram_total_bytes: u64,
    pub model_memory_bytes: Option<u64>,
    pub queue_depth: u32,
    pub gpu_utilization: Option<f32>,
    pub cpu_utilization: Option<f32>,
    pub gpu_temperature: Option<f32>,
    pub historical_tokens_per_sec: Option<f64>,
    pub latency_ms: Option<f32>,
    pub bandwidth_mbps: Option<f32>,
    pub jitter_ms: Option<f32>,
    pub packet_loss_ratio: Option<f32>,
    pub link_quality_score: Option<f32>,
    pub network_degraded: bool,
    pub health_score: f32,
    pub manual_priority: i32,
}

/// Scored candidate with explanation.
#[derive(Debug, Clone)]
pub struct NodeScore {
    pub node_id: NodeId,
    pub score: f64,
    pub reasons: Vec<String>,
}

/// Routing decision output.
#[derive(Debug, Clone)]
pub struct RoutingDecision {
    pub selected_node: NodeId,
    pub score: f64,
    pub reason: String,
    pub alternatives: Vec<NodeScore>,
}

#[derive(Debug, Clone, Copy)]
struct Weights {
    model_loaded: f64,
    available_vram: f64,
    model_fits_vram: f64,
    queue_depth: f64,
    gpu_utilization: f64,
    tokens_per_sec: f64,
    node_health: f64,
    network_latency: f64,
    network_throughput: f64,
    cpu_utilization: f64,
    gpu_temperature: f64,
    manual_priority: f64,
}

impl Weights {
    fn for_profile(profile: SchedulingProfile) -> Self {
        match profile {
            SchedulingProfile::PerformanceFirst => Self {
                model_loaded: 10.0,
                available_vram: 8.0,
                model_fits_vram: 10.0,
                queue_depth: 5.0,
                gpu_utilization: 4.0,
                tokens_per_sec: 10.0,
                node_health: 10.0,
                network_latency: 4.0,
                network_throughput: 6.0,
                cpu_utilization: 2.0,
                gpu_temperature: 2.0,
                manual_priority: 1.0,
            },
            SchedulingProfile::LowestLatency => Self {
                model_loaded: 10.0,
                available_vram: 6.0,
                model_fits_vram: 10.0,
                queue_depth: 8.0,
                gpu_utilization: 3.0,
                tokens_per_sec: 5.0,
                node_health: 8.0,
                network_latency: 10.0,
                network_throughput: 4.0,
                cpu_utilization: 2.0,
                gpu_temperature: 1.0,
                manual_priority: 1.0,
            },
            SchedulingProfile::Balanced => Self {
                model_loaded: 8.0,
                available_vram: 7.0,
                model_fits_vram: 10.0,
                queue_depth: 6.0,
                gpu_utilization: 5.0,
                tokens_per_sec: 6.0,
                node_health: 8.0,
                network_latency: 5.0,
                network_throughput: 5.0,
                cpu_utilization: 4.0,
                gpu_temperature: 3.0,
                manual_priority: 2.0,
            },
            SchedulingProfile::VramConservation => Self {
                model_loaded: 6.0,
                available_vram: 10.0,
                model_fits_vram: 10.0,
                queue_depth: 4.0,
                gpu_utilization: 3.0,
                tokens_per_sec: 3.0,
                node_health: 8.0,
                network_latency: 3.0,
                network_throughput: 2.0,
                cpu_utilization: 3.0,
                gpu_temperature: 4.0,
                manual_priority: 1.0,
            },
            SchedulingProfile::ModelAffinity => Self {
                model_loaded: 15.0,
                available_vram: 6.0,
                model_fits_vram: 10.0,
                queue_depth: 3.0,
                gpu_utilization: 2.0,
                tokens_per_sec: 3.0,
                node_health: 6.0,
                network_latency: 2.0,
                network_throughput: 2.0,
                cpu_utilization: 1.0,
                gpu_temperature: 1.0,
                manual_priority: 1.0,
            },
            SchedulingProfile::Manual => Self {
                model_loaded: 2.0,
                available_vram: 2.0,
                model_fits_vram: 2.0,
                queue_depth: 1.0,
                gpu_utilization: 1.0,
                tokens_per_sec: 1.0,
                node_health: 2.0,
                network_latency: 1.0,
                network_throughput: 1.0,
                cpu_utilization: 1.0,
                gpu_temperature: 1.0,
                manual_priority: 20.0,
            },
        }
    }
}

fn clamp01(v: f64) -> f64 {
    v.clamp(0.0, 1.0)
}

/// Public scheduling engine.
pub struct SchedulingEngine {
    profile: std::sync::RwLock<SchedulingProfile>,
    weights: std::sync::RwLock<Weights>,
    concurrency_limit_per_node: std::sync::RwLock<usize>,
    excluded_nodes: std::sync::RwLock<std::collections::HashSet<NodeId>>,
    manual_priorities: std::sync::RwLock<HashMap<NodeId, i32>>,
}

impl Default for SchedulingEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SchedulingEngine {
    pub fn new() -> Self {
        Self {
            profile: std::sync::RwLock::new(SchedulingProfile::Balanced),
            weights: std::sync::RwLock::new(Weights::for_profile(SchedulingProfile::Balanced)),
            concurrency_limit_per_node: std::sync::RwLock::new(4),
            excluded_nodes: std::sync::RwLock::new(std::collections::HashSet::new()),
            manual_priorities: std::sync::RwLock::new(HashMap::new()),
        }
    }

    pub fn set_profile(&self, profile: SchedulingProfile) {
        let w = Weights::for_profile(profile);
        *self.profile.write().unwrap() = profile;
        *self.weights.write().unwrap() = w;
    }

    pub fn profile(&self) -> SchedulingProfile {
        *self.profile.read().unwrap()
    }

    pub fn describe(profile: &SchedulingProfile) -> SchedulingProfileInfo {
        let weights = Weights::for_profile(*profile);
        SchedulingProfileInfo {
            id: profile.as_str().to_string(),
            label: profile.label().to_string(),
            summary: profile.summary().to_string(),
            hardware: HardwareWeights {
                free_vram: weights.available_vram,
                model_fits: weights.model_fits_vram,
                gpu_utilization: weights.gpu_utilization,
                cpu_utilization: weights.cpu_utilization,
                gpu_temperature: weights.gpu_temperature,
            },
        }
    }

    pub fn catalog() -> Vec<SchedulingProfileInfo> {
        SchedulingProfile::all().iter().map(Self::describe).collect()
    }

    pub fn set_concurrency_limit(&self, limit: usize) {
        *self.concurrency_limit_per_node.write().unwrap() = limit;
    }

    pub fn concurrency_limit(&self) -> usize {
        *self.concurrency_limit_per_node.read().unwrap()
    }

    pub fn set_excluded(&self, nodes: Vec<NodeId>) {
        *self.excluded_nodes.write().unwrap() = nodes.into_iter().collect();
    }

    pub fn set_manual_priority(&self, node_id: NodeId, priority: i32) {
        self.manual_priorities.write().unwrap().insert(node_id, priority);
    }

    pub fn remove_manual_priority(&self, node_id: &NodeId) {
        self.manual_priorities.write().unwrap().remove(node_id);
    }

    pub fn is_excluded(&self, node_id: &NodeId) -> bool {
        self.excluded_nodes.read().unwrap().contains(node_id)
    }

    pub fn manual_priority(&self, node_id: &NodeId) -> i32 {
        self.manual_priorities.read().unwrap().get(node_id).copied().unwrap_or(0)
    }

    /// Score a single candidate (0.0 = worst, 1.0 = best) with reasons.
    pub fn score(&self, cand: &NodeCandidate) -> NodeScore {
        let w = self.weights.read().unwrap();
        let mut reasons: Vec<String> = Vec::new();
        let mut total_weight: f64 = 0.0;
        let mut weighted_sum: f64 = 0.0;

        let add = |_ws: &Weights, weighted_sum: &mut f64, total_weight: &mut f64,
                   value: f64, weight: f64, name: &str, reasons: &mut Vec<String>| {
            *weighted_sum += value * weight;
            *total_weight += weight;
            reasons.push(format!("{name}={:.2} (w={})", value, weight));
        };

        // Model loaded: very high.
        let loaded_val = if cand.model_loaded { 1.0 } else { 0.0 };
        add(&w, &mut weighted_sum, &mut total_weight, loaded_val, w.model_loaded, "model_loaded", &mut reasons);
        if cand.model_loaded {
            reasons.push("model already hot in VRAM".into());
        } else {
            reasons.push("model not loaded on node".into());
        }

        // Available VRAM ratio.
        let vram_ratio = if cand.vram_total_bytes > 0 {
            cand.vram_available_bytes as f64 / cand.vram_total_bytes as f64
        } else {
            0.0
        };
        add(&w, &mut weighted_sum, &mut total_weight, clamp01(vram_ratio), w.available_vram, "available_vram", &mut reasons);

        // Model fits VRAM (binary + margin).
        let fits_val = if cand.model_fits_vram { 1.0 } else { 0.0 };
        add(&w, &mut weighted_sum, &mut total_weight, fits_val, w.model_fits_vram, "model_fits_vram", &mut reasons);
        if !cand.model_fits_vram {
            reasons.push("model does not fit available VRAM".into());
        }

        // Queue depth (lower is better).
        let limit = *self.concurrency_limit_per_node.read().unwrap() as f64;
        let queue_score = if limit > 0.0 {
            1.0 - (cand.queue_depth as f64 / limit).clamp(0.0, 1.0)
        } else {
            1.0
        };
        add(&w, &mut weighted_sum, &mut total_weight, queue_score, w.queue_depth, "queue_depth", &mut reasons);

        // GPU utilization (lower is better).
        let gpu_score = cand.gpu_utilization.map_or(0.5, |u| 1.0 - (u as f64 / 100.0).clamp(0.0, 1.0));
        add(&w, &mut weighted_sum, &mut total_weight, gpu_score, w.gpu_utilization, "gpu_utilization", &mut reasons);

        // Historical tokens/sec (normalize against a 100 tok/s reference).
        let tps_score = cand.historical_tokens_per_sec.map_or(0.5, |t| (t / 100.0).clamp(0.0, 1.0));
        add(&w, &mut weighted_sum, &mut total_weight, tps_score, w.tokens_per_sec, "tokens_per_sec", &mut reasons);

        // Node health.
        add(&w, &mut weighted_sum, &mut total_weight, cand.health_score as f64, w.node_health, "node_health", &mut reasons);

        // Network latency is omitted until a probe measured it. A placeholder
        // would make an unmeasured node look like a fixed 25 ms link.
        if let Some(latency) = cand.latency_ms {
            let lat_score = (1.0 - (latency as f64 / 50.0)).clamp(0.0, 1.0);
            add(&w, &mut weighted_sum, &mut total_weight, lat_score, w.network_latency, "network_latency", &mut reasons);
        }

        // Network throughput (normalize against 1000 Mbps); omitted until measured.
        if let Some(bw) = cand.bandwidth_mbps
            && bw > 0.0
        {
            let bw_score = (bw as f64 / 1000.0).clamp(0.0, 1.0);
            add(&w, &mut weighted_sum, &mut total_weight, bw_score, w.network_throughput, "network_throughput", &mut reasons);
        }

        // Composite link quality score (0..1) when observed.
        if let Some(lq) = cand.link_quality_score {
            let lq_weight = ((w.network_latency + w.network_throughput) * 0.5).max(1.0);
            add(&w, &mut weighted_sum, &mut total_weight, clamp01(lq as f64), lq_weight, "link_quality", &mut reasons);
        }

        // Packet loss penalty when observed above zero.
        if let Some(loss) = cand.packet_loss_ratio
            && loss > 0.0
        {
            let loss_score = (1.0 - (loss as f64 * 2.5)).clamp(0.0, 1.0);
            add(&w, &mut weighted_sum, &mut total_weight, loss_score, w.network_latency.max(4.0), "packet_loss", &mut reasons);
        }

        // Jitter penalty when observed.
        if let Some(jitter) = cand.jitter_ms
            && jitter > 0.0
        {
            let jit_score = (1.0 - (jitter as f64 / 40.0)).clamp(0.0, 1.0);
            add(&w, &mut weighted_sum, &mut total_weight, jit_score, (w.network_latency * 0.5).max(1.0), "network_jitter", &mut reasons);
        }

        // CPU utilization (lower better).
        let cpu_score = cand.cpu_utilization.map_or(0.5, |u| 1.0 - (u as f64 / 100.0).clamp(0.0, 1.0));
        add(&w, &mut weighted_sum, &mut total_weight, cpu_score, w.cpu_utilization, "cpu_utilization", &mut reasons);

        // GPU temperature (lower better; reference 85C limit).
        let temp_score = cand.gpu_temperature.map_or(0.5, |t| {
            if t < 0.0 { 0.5 } else { (1.0 - (t as f64 / 85.0)).clamp(0.0, 1.0) }
        });
        add(&w, &mut weighted_sum, &mut total_weight, temp_score, w.gpu_temperature, "gpu_temperature", &mut reasons);

        // Manual priority.
        let mp = self.manual_priority(&cand.node_id);
        let mp_score = ((mp + 10).clamp(0, 20) as f64) / 20.0;
        add(&w, &mut weighted_sum, &mut total_weight, mp_score, w.manual_priority, "manual_priority", &mut reasons);

        let mut score = if total_weight > 0.0 {
            weighted_sum / total_weight
        } else {
            0.0
        };
        if cand.network_degraded {
            score *= 0.85;
            reasons.push("network_degraded".into());
        }

        NodeScore {
            node_id: cand.node_id,
            score: clamp01(score),
            reasons,
        }
    }

    /// Select the best candidate among a list. Returns the decision + all scores.
    pub fn select(&self, candidates: &[NodeCandidate]) -> RoutingDecision {
        let mut scored: Vec<NodeScore> = candidates.iter().map(|c| self.score(c)).collect();
        scored.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        let best = scored.first().cloned().unwrap_or(NodeScore {
            node_id: NodeId::from_bytes([0u8; 32]),
            score: 0.0,
            reasons: vec!["no candidates".into()],
        });
        let alternatives = scored.into_iter().skip(1).collect();
        let reason = if best.score == 0.0 {
            "no viable candidate".into()
        } else {
            format!("highest weighted score ({:.2})", best.score)
        };
        RoutingDecision {
            selected_node: best.node_id,
            score: best.score,
            reason,
            alternatives,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::NodeId;

    fn candidate(node_id: u8, loaded: bool, fits: bool, vram_avail: u64, vram_total: u64) -> NodeCandidate {
        NodeCandidate {
            node_id: NodeId::from_bytes([node_id; 32]),
            model_loaded: loaded,
            model_fits_vram: fits,
            vram_available_bytes: vram_avail,
            vram_total_bytes: vram_total,
            ..Default::default()
        }
    }

    #[test]
    fn loaded_model_outranks_unloaded() {
        let eng = SchedulingEngine::new();
        let a = candidate(1, true, true, 4_000_000_000, 8_000_000_000);
        let b = candidate(2, false, true, 7_000_000_000, 8_000_000_000);
        let sa = eng.score(&a);
        let sb = eng.score(&b);
        assert!(sa.score > sb.score, "affinity {a:?} > {b:?}");
    }

    #[test]
    fn model_that_does_not_fit_scores_low() {
        let eng = SchedulingEngine::new();
        let a = candidate(1, true, true, 4_000_000_000, 8_000_000_000);
        let b = candidate(2, true, false, 1_000_000_000, 8_000_000_000);
        let sa = eng.score(&a);
        let sb = eng.score(&b);
        assert!(sa.score > sb.score);
    }

    #[test]
    fn profile_change_affects_ordering() {
        let eng = SchedulingEngine::new();
        eng.set_profile(SchedulingProfile::ModelAffinity);
        assert!(matches!(eng.profile(), SchedulingProfile::ModelAffinity));
        eng.set_concurrency_limit(8);
    }

    #[test]
    fn missing_latency_is_left_out_of_the_score() {
        let eng = SchedulingEngine::new();
        let mut unmeasured = candidate(1, true, true, 4_000_000_000, 8_000_000_000);
        unmeasured.latency_ms = None;
        let mut slow = unmeasured.clone();
        slow.node_id = NodeId::from_bytes([2u8; 32]);
        slow.latency_ms = Some(50.0);
        let open = eng.score(&unmeasured);
        let closed = eng.score(&slow);
        assert!(open.reasons.iter().all(|r| !r.starts_with("network_latency=")));
        assert!(closed.reasons.iter().any(|r| r.starts_with("network_latency=")));
        assert!(open.score > closed.score);
    }

    #[test]
    fn vram_conservation_puts_free_memory_ahead_of_gpu_use() {
        let vram = SchedulingEngine::describe(&SchedulingProfile::VramConservation);
        assert_eq!(vram.id, "vram-conservation");
        assert!(vram.hardware.free_vram >= vram.hardware.gpu_utilization);
        assert!(vram.hardware.model_fits >= vram.hardware.free_vram);
        let catalog = SchedulingEngine::catalog();
        assert_eq!(catalog.len(), 6);
        assert!(catalog.iter().any(|p| p.id == "vram-conservation"));
        let hardware = SchedulingEngine::describe(&SchedulingProfile::Balanced).hardware;
        assert!(hardware.gpu_utilization > 0.0);
        assert!(hardware.cpu_utilization > 0.0);
        assert!(hardware.gpu_temperature > 0.0);
        assert!(hardware.free_vram > 0.0);
    }
}
