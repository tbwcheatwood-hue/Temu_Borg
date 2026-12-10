//! Data plane: smart inference routing.
//!
//! Implements model-affinity and load-balanced routing over the swarm.
//! The gateway forwards accepted requests to the selected node's LM
//! Studio REST API (`http://<ip>:1234/v1`).
//!
//! A node is a candidate for a model only when the model registry says that
//! node actually has the model, so a request can never fall through to
//! whatever model happens to be loaded elsewhere.

use crate::config::SchedulingProfile;
use crate::control::SwarmControl;
use crate::control::scheduler::{NodeCandidate, NodeScore, SchedulingEngine};
use crate::data::preflight::{self, LinkPenalty};
use crate::discovery::format_http_origin;
use crate::identity::NodeId;
use crate::link::{LinkQualityTier, RoutePreference};
use anyhow::Result;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

/// Port LM Studio's REST API listens on, on every node.
pub const LMS_PORT: u16 = 1234;

/// Routing mode selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutingMode {
    ModelAffinity,
    LoadBalanced,
}

/// Optional routing constraints and affinity context.
#[derive(Debug, Clone)]
pub struct RouteOptions {
    pub affinity_key: Option<String>,
    pub required_role: Option<String>,
    pub required_os: Option<String>,
    pub pref: RoutePreference,
    pub heavy_context: bool,
    pub exclude_nodes: Vec<NodeId>,
    pub allow_cold_wait: bool,
    /// Streaming chat: relayed and jittery peers cost more link points.
    pub interactive: bool,
    /// Cross-session prefix hash of the request head. A matching entry boosts
    /// the node that already holds that KV prefix, below explicit pins.
    pub prefix_hash: Option<u64>,
}

impl Default for RouteOptions {
    fn default() -> Self {
        Self {
            affinity_key: None,
            required_role: None,
            required_os: None,
            pref: RoutePreference::Balanced,
            heavy_context: false,
            exclude_nodes: Vec::new(),
            allow_cold_wait: true,
            interactive: false,
            prefix_hash: None,
        }
    }
}

/// Result of a routing decision.
pub struct RouteTarget {
    pub node_id: NodeId,
    pub inference_addr: String, // e.g. "http://100.64.0.5:8080" or "http://10.0.0.5:1234"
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
    /// True when remote traffic is proxied through the peer's `:8080` gateway.
    pub via_gateway: bool,
    /// True when Sticky KV-Cache Affinity pinned this request to its previous node.
    pub affinity_hit: bool,
    /// True when the selected node already had `model` warm in VRAM.
    pub warm: bool,
    /// Link-quality penalty that applied to the winner, with its reason.
    pub link_penalty: Option<String>,
    /// True when a cross-session prefix hash, not a client pin, chose this node.
    pub prefix_cache_hit: bool,
}

/// A scored candidate plus the link penalty its route carries.
#[derive(Clone)]
struct CandidateSlot {
    score: NodeScore,
    cand: NodeCandidate,
    penalty: LinkPenalty,
    /// Boost when this node already holds the request's KV prefix.
    prefix_boost: f64,
    /// Points removed for an active thermal/power throttle.
    thermal_penalty: f64,
    /// Why the thermal penalty applied, when it did.
    thermal_reason: Option<String>,
}

impl CandidateSlot {
    /// Scheduler score after link, prefix-cache and thermal weighting.
    fn effective(&self) -> f64 {
        self.score.score - self.penalty.penalty + self.prefix_boost - self.thermal_penalty
    }
}

#[derive(Debug, Clone)]
struct AffinityEntry {
    node_id: NodeId,
    model: String,
    updated_at: Instant,
}

/// Compute the required free VRAM floor in bytes: `max(total * percent / 100, min_mb * 1 MiB)`.
pub fn vram_floor_bytes(vram_total: u64, floor_percent: f32, floor_min_mb: u64) -> u64 {
    if vram_total == 0 {
        return 0;
    }
    let pct_bytes = ((vram_total as f64) * (floor_percent.max(0.0) as f64) / 100.0) as u64;
    let min_bytes = floor_min_mb.saturating_mul(1024 * 1024);
    pct_bytes.max(min_bytes)
}

/// Smart router implementation.
pub struct Router {
    swarm: Arc<SwarmControl>,
    scheduling: Arc<SchedulingEngine>,
    mode: RwLock<RoutingMode>,
    affinity: RwLock<HashMap<String, AffinityEntry>>,
    /// Cross-session prefix cache. Absent until the daemon attaches one.
    prefix_cache: RwLock<Option<Arc<crate::data::prefix_cache::PrefixCache>>>,
}

impl Router {
    /// Attach the cross-session prefix cache. Without it, routing is unchanged.
    pub fn set_prefix_cache(&self, cache: Arc<crate::data::prefix_cache::PrefixCache>) {
        *self.prefix_cache.write().unwrap() = Some(cache);
    }

    /// Thermal/power penalty for one node, from its last hardware snapshot.
    fn thermal_penalty(&self, node_id: &NodeId) -> (f64, Option<String>) {
        let cfg = self.swarm.config().thermal.clone();
        if !cfg.enabled {
            return (0.0, None);
        }
        let Some(info) = self.swarm.node_info(node_id) else {
            return (0.0, None);
        };
        let Some(hw) = info.hardware.as_ref() else {
            return (0.0, None);
        };
        let penalty = crate::hardware::thermal::thermal_penalty(&hw.gpus, &cfg);
        (penalty.penalty, penalty.reason)
    }

    pub fn new(swarm: Arc<SwarmControl>, scheduling: Arc<SchedulingEngine>) -> Self {
        Self {
            swarm,
            scheduling,
            mode: RwLock::new(RoutingMode::ModelAffinity),
            affinity: RwLock::new(HashMap::new()),
            prefix_cache: RwLock::new(None),
        }
    }

    pub fn set_mode(&self, mode: RoutingMode) {
        *self.mode.write().unwrap() = mode;
    }

    pub fn mode(&self) -> RoutingMode {
        *self.mode.read().unwrap()
    }

    pub fn get_affinity(&self, key: &str) -> Option<(NodeId, String)> {
        let map = self.affinity.read().unwrap();
        map.get(key).map(|e| (e.node_id, e.model.clone()))
    }

    pub fn set_affinity(&self, key: String, node_id: NodeId, model: String) {
        let mut map = self.affinity.write().unwrap();
        if map.len() >= 4096
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, v)| v.updated_at)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(
            key,
            AffinityEntry {
                node_id,
                model,
                updated_at: Instant::now(),
            },
        );
    }

    pub fn clear_affinity_for_node(&self, node_id: &NodeId) {
        self.affinity
            .write()
            .unwrap()
            .retain(|_, v| &v.node_id != node_id);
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
        self.route_with_options(
            model,
            RouteOptions {
                pref,
                ..Default::default()
            },
        )
        .await
    }

    /// Select the best node honoring Sticky KV-Cache Affinity, Warm-Node First,
    /// model pinning/locking, VRAM floors, swap cooldowns, concurrency wait
    /// windows, drain bypass, and circuit-breaker exclusions.
    pub async fn route_with_options(
        &self,
        model: &str,
        opts: RouteOptions,
    ) -> Result<Option<RouteTarget>> {
        Ok(self
            .route_internal(model, opts, false)
            .await?
            .map(|(target, _)| target))
    }

    /// Atomically select a node AND acquire its `ActiveRequestGuard` slot in
    /// one operation so concurrent dispatches cannot exceed `max_concurrency`.
    pub async fn route_and_reserve(
        &self,
        model: &str,
        opts: RouteOptions,
    ) -> Result<Option<(RouteTarget, crate::control::vram_broker::ActiveRequestGuard)>> {
        Ok(self
            .route_internal(model, opts, true)
            .await?
            .and_then(|(target, guard)| guard.map(|g| (target, g))))
    }

    async fn route_internal(
        &self,
        model: &str,
        opts: RouteOptions,
        reserve: bool,
    ) -> Result<
        Option<(
            RouteTarget,
            Option<crate::control::vram_broker::ActiveRequestGuard>,
        )>,
    > {
        let mode = *self.mode.read().unwrap();
        let cfg = self.swarm.config().clone();
        let global_limit = self.scheduling.concurrency_limit();
        let wait_window = Duration::from_millis(cfg.scheduling.warm_wait_window_ms);

        let all_candidates = self.candidate_nodes(model, &opts).await?;
        if all_candidates.is_empty() {
            return Ok(None);
        }

        let node_limit_for = |node_id: &NodeId| -> usize {
            self.swarm
                .node_info(node_id)
                .and_then(|n| n.max_concurrency)
                .unwrap_or(global_limit)
        };

        let try_take_slot = |node_id: &NodeId| -> (
            bool,
            Option<crate::control::vram_broker::ActiveRequestGuard>,
        ) {
            let limit = node_limit_for(node_id);
            if reserve {
                match self.swarm.vram_broker().try_acquire_request_guard(
                    *node_id,
                    model.to_string(),
                    limit,
                ) {
                    Some(guard) => (true, Some(guard)),
                    None => (false, None),
                }
            } else {
                let depth = self.swarm.vram_broker().in_flight_count(*node_id);
                let ok = limit == 0 || (depth as usize) < limit;
                (ok, None)
            }
        };

        // 1. Sticky KV-Cache Affinity check.
        if let Some(ref aff_key) = opts.affinity_key
            && let Some((pinned_id, pinned_model)) = self.get_affinity(aff_key)
            && pinned_model == model
            && !opts.exclude_nodes.contains(&pinned_id)
            && let Some(pinned_cand) = all_candidates.iter().find(|c| c.node_id == pinned_id)
        {
            let mut acquired = if self.swarm.execution_ready(&pinned_id) {
                try_take_slot(&pinned_id)
            } else {
                (false, None)
            };
            if !acquired.0 && opts.allow_cold_wait && !wait_window.is_zero() {
                let deadline = Instant::now() + wait_window;
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() || !self.swarm.execution_ready(&pinned_id) {
                        break;
                    }
                    let broker = self.swarm.vram_broker();
                    let notified = broker.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    acquired = try_take_slot(&pinned_id);
                    if acquired.0 {
                        break;
                    }
                    let _ = tokio::time::timeout(remaining, notified).await;
                    if !self.swarm.execution_ready(&pinned_id) {
                        break;
                    }
                    acquired = try_take_slot(&pinned_id);
                    if acquired.0 {
                        break;
                    }
                }
            }
            if acquired.0 && self.swarm.execution_ready(&pinned_id) {
                // Affinity is a hard pin. `candidate_nodes` already dropped
                // draining and degraded pins, so a live pin wins even when a
                // different peer has a better link.
                let score = self.scheduling.score(pinned_cand);
                let penalty = self.link_penalty(&pinned_id, opts.interactive);
                let mut reason = format!("sticky kv-cache affinity ({})", score.reasons.join(", "));
                if let Some(ref why) = penalty.reason {
                    reason.push_str(&format!("; link {why}"));
                }
                if let Some(target) = self.build_route_target(
                    pinned_cand,
                    model,
                    mode,
                    score.score,
                    reason,
                    opts.pref,
                    true,
                    pinned_cand.model_loaded,
                    false,
                    penalty.reason.clone(),
                ) {
                    return Ok(Some((target, acquired.1)));
                }
            }
        }

        // 2. Partition into warm vs eligible cold candidates.
        let floor_pct = cfg.scheduling.vram_floor_percent;
        let floor_min_mb = cfg.scheduling.vram_floor_min_mb;

        let mut warm_candidates: Vec<CandidateSlot> = Vec::new();
        let mut cold_candidates: Vec<CandidateSlot> = Vec::new();

        for cand in all_candidates {
            let info = self.swarm.node_info(&cand.node_id);
            let is_locked = self.swarm.vram_broker().is_node_locked(cand.node_id)
                || info.as_ref().is_some_and(|n| n.lock_loaded_model);
            let cooldown_active = self
                .swarm
                .vram_broker()
                .cooldown_remaining(cand.node_id)
                .is_some();
            let floor_bytes = vram_floor_bytes(cand.vram_total_bytes, floor_pct, floor_min_mb);
            let floor_ok = cand.vram_total_bytes == 0 || cand.vram_available_bytes >= floor_bytes;

            let score = self.scheduling.score(&cand);
            // Link-quality weighting: a relayed or jittery peer loses points
            // against a direct one, but a warm node still beats a cold node.
            let penalty = self.link_penalty(&cand.node_id, opts.interactive);
            // Prefix-cache affinity: below an explicit client pin (handled
            // above) and above cold/unmatched peers. Expired entries miss.
            let prefix_boost = if let Some(hash) = opts.prefix_hash {
                let cfg = self.swarm.config().prefix_cache.clone();
                let cache = self.prefix_cache.read().unwrap();
                match cache.as_ref() {
                    Some(cache) if cfg.enabled => match cache.lookup(hash) {
                        Some(hit) if hit.node_id == cand.node_id && hit.model == model => {
                            cfg.affinity_boost
                        }
                        _ => 0.0,
                    },
                    _ => 0.0,
                }
            } else {
                0.0
            };
            let (thermal_penalty, thermal_reason) = self.thermal_penalty(&cand.node_id);
            let slot = CandidateSlot {
                score,
                cand,
                penalty,
                prefix_boost,
                thermal_penalty,
                thermal_reason,
            };
            if slot.cand.model_loaded {
                if !opts.heavy_context || floor_ok {
                    warm_candidates.push(slot);
                }
            } else {
                // Cold node: never trigger swap on locked node, cooldown node, or below VRAM floor.
                if !is_locked && !cooldown_active && floor_ok {
                    cold_candidates.push(slot);
                }
            }
        }

        let sort_scored = |list: &mut Vec<CandidateSlot>| {
            list.sort_by(|a, b| {
                b.effective()
                    .partial_cmp(&a.effective())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        };
        sort_scored(&mut warm_candidates);
        sort_scored(&mut cold_candidates);

        // 3. Warm-node first: if warm candidates exist, check if any is free;
        //    if all warm candidates are busy, wait up to `warm_wait_window_ms` before cold failover.
        let try_pick_from = |list: &[CandidateSlot], check_ready: bool| {
            for slot in list {
                if check_ready && !self.swarm.execution_ready(&slot.cand.node_id) {
                    continue;
                }
                let (ok, guard) = try_take_slot(&slot.cand.node_id);
                if ok {
                    return Some((slot.clone(), guard));
                }
            }
            None
        };

        let selected = if !warm_candidates.is_empty() {
            let mut chosen = try_pick_from(&warm_candidates, false);

            if chosen.is_none() && opts.allow_cold_wait && !wait_window.is_zero() {
                let deadline = Instant::now() + wait_window;
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let broker = self.swarm.vram_broker();
                    let notified = broker.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    chosen = try_pick_from(&warm_candidates, true);
                    if chosen.is_some() {
                        break;
                    }
                    let _ = tokio::time::timeout(remaining, notified).await;
                    chosen = try_pick_from(&warm_candidates, true);
                    if chosen.is_some() {
                        break;
                    }
                }
            }

            chosen.or_else(|| try_pick_from(&cold_candidates, true))
        } else {
            try_pick_from(&cold_candidates, false)
        };

        let Some((slot, guard)) = selected else {
            return Ok(None);
        };
        let CandidateSlot {
            score,
            cand,
            penalty,
            prefix_boost,
            thermal_penalty,
            thermal_reason,
        } = slot;

        if let Some(ref aff_key) = opts.affinity_key {
            self.set_affinity(aff_key.clone(), cand.node_id, model.to_string());
        }

        let mut reason = score.reasons.join(", ");
        if let Some(ref why) = penalty.reason {
            reason.push_str(&format!("; link penalty {why} (-{:.1})", penalty.penalty));
        }
        if prefix_boost > 0.0 {
            reason.push_str(&format!("; prefix cache hit (+{prefix_boost:.1})"));
        }
        if thermal_penalty > 0.0 {
            let why = thermal_reason.as_deref().unwrap_or("thermal throttle");
            reason.push_str(&format!("; thermal penalty {why} (-{thermal_penalty:.1})"));
        }
        let target = self.build_route_target(
            &cand,
            model,
            mode,
            score.score,
            reason,
            opts.pref,
            false,
            cand.model_loaded,
            prefix_boost > 0.0,
            penalty.reason.clone(),
        );
        Ok(target.map(|t| (t, guard)))
    }

    /// Live link-quality penalty for one node, from Tailscale path, RTT,
    /// jitter and packet loss. The local node is never penalized.
    fn link_penalty(&self, node_id: &NodeId, interactive: bool) -> LinkPenalty {
        if *node_id == self.swarm.identity() {
            return LinkPenalty {
                penalty: 0.0,
                reason: None,
            };
        }
        let Some(info) = self.swarm.node_info(node_id) else {
            return LinkPenalty {
                penalty: 0.0,
                reason: None,
            };
        };
        let metrics = info.active_link_metrics();
        let rtt_ms = info
            .effective_rtt_ms()
            .or_else(|| info.link.as_ref().map(|l| f64::from(l.latency_ms)));
        let jitter_ms = metrics
            .and_then(|m| m.jitter_ms)
            .or_else(|| info.link.as_ref().and_then(|l| l.jitter_ms));
        let packet_loss_ratio = metrics
            .filter(|m| m.sample_count > 0)
            .map(|m| m.packet_loss_ratio)
            .or_else(|| info.link.as_ref().and_then(|l| l.packet_loss_ratio));
        preflight::link_penalty(
            info.tailscale_path.as_deref(),
            rtt_ms,
            jitter_ms,
            packet_loss_ratio,
            interactive,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_route_target(
        &self,
        cand: &NodeCandidate,
        model: &str,
        mode: RoutingMode,
        score: f64,
        reason: String,
        pref: RoutePreference,
        affinity_hit: bool,
        warm: bool,
        prefix_cache_hit: bool,
        link_penalty: Option<String>,
    ) -> Option<RouteTarget> {
        let info = self.swarm.node_info(&cand.node_id)?;
        let is_local = cand.node_id == self.swarm.identity();
        if is_local {
            let port = self.swarm.config().node.inference_port;
            let inference_port = if port == 0 { LMS_PORT } else { port };
            if info.api_port == 0 {
                return None;
            }
            let api_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), info.api_port);
            return Some(RouteTarget {
                node_id: cand.node_id,
                inference_addr: self.swarm.config().node.effective_inference_base(),
                api_addr,
                backup_inference_addrs: Vec::new(),
                backup_api_addrs: Vec::new(),
                selected_endpoint: Some(api_addr),
                model: model.to_string(),
                mode,
                score,
                reason: if reason.is_empty() {
                    format!("local :{inference_port}")
                } else {
                    reason
                },
                via_gateway: false,
                affinity_hit,
                warm,
                prefix_cache_hit,
                link_penalty: link_penalty.clone(),
            });
        }

        let proxy_via_gateway = self.swarm.config().gateway.proxy_via_gateway;
        let ordered_eps = self.swarm.select_endpoints_for(&cand.node_id, pref);
        let (primary_ip, primary_api_port, primary_inf_port, backups) =
            if let Some(first) = ordered_eps.first() {
                let inf = if first.inference_port == 0 {
                    if info.inference_port == 0 {
                        LMS_PORT
                    } else {
                        info.inference_port
                    }
                } else {
                    first.inference_port
                };
                let rest: Vec<(String, SocketAddr)> = ordered_eps
                    .iter()
                    .skip(1)
                    .map(|ep| {
                        let b_port = if proxy_via_gateway {
                            ep.api_port
                        } else if ep.inference_port == 0 {
                            inf
                        } else {
                            ep.inference_port
                        };
                        (format_http_origin(ep.address, b_port), ep.socket_addr())
                    })
                    .collect();
                (first.address, first.api_port, inf, rest)
            } else {
                let inf = if info.inference_port == 0 {
                    LMS_PORT
                } else {
                    info.inference_port
                };
                (info.address, info.api_port, inf, Vec::new())
            };

        if primary_api_port == 0 {
            return None;
        }
        let api_addr = SocketAddr::new(primary_ip, primary_api_port);
        let primary_target_port = if proxy_via_gateway {
            primary_api_port
        } else {
            primary_inf_port
        };
        let backup_inference_addrs = backups.iter().map(|(u, _)| u.clone()).collect();
        let backup_api_addrs = backups.into_iter().map(|(_, sa)| sa).collect();
        Some(RouteTarget {
            node_id: cand.node_id,
            inference_addr: format_http_origin(primary_ip, primary_target_port),
            api_addr,
            backup_inference_addrs,
            backup_api_addrs,
            selected_endpoint: Some(api_addr),
            model: model.to_string(),
            mode,
            score,
            reason,
            via_gateway: proxy_via_gateway,
            affinity_hit,
            warm,
            prefix_cache_hit,
            link_penalty,
        })
    }

    /// Nodes that hold `model`: this node plus trusted, healthy, non-draining peers.
    async fn candidate_nodes(
        &self,
        model: &str,
        opts: &RouteOptions,
    ) -> Result<Vec<NodeCandidate>> {
        let local_id = self.swarm.identity();
        let local_ready = self.swarm.execution_ready(&local_id);
        let peers = self.swarm.schedulable_nodes();

        let matches_filters = |info: &crate::control::NodeInfo| -> bool {
            if opts.exclude_nodes.contains(&info.node_id) {
                return false;
            }
            if info.draining || info.circuit_open || !info.accepting_workloads {
                return false;
            }
            if let Some(ref role) = opts.required_role
                && !info.roles.is_empty()
                && !info.roles.iter().any(|r| r.eq_ignore_ascii_case(role))
            {
                return false;
            }
            if let Some(ref os) = opts.required_os
                && !info.os.eq_ignore_ascii_case(os)
            {
                return false;
            }
            true
        };

        let local_info = self.swarm.node_info(&local_id);
        let (local_has, peer_has) = {
            let registry_arc = self.swarm.registry();
            let registry = registry_arc.read().unwrap();
            let local_has = local_ready
                && local_info.as_ref().is_some_and(matches_filters)
                && registry
                    .models_on_node(&local_id)
                    .iter()
                    .any(|m| m.id == model);
            let peer_has: Vec<bool> = peers
                .iter()
                .map(|p| {
                    matches_filters(p)
                        && registry
                            .models_on_node(&p.node_id)
                            .iter()
                            .any(|m| m.id == model)
                })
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

        let (model_entry, loaded) = {
            let reg = self.swarm.registry();
            let guard = reg.read().unwrap();
            (
                guard.get(model).cloned(),
                guard.is_loaded_on(model, &node_id),
            )
        };
        let model_mem = model_entry
            .as_ref()
            .and_then(|m| m.memory_requirement_bytes);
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
            historical_tokens_per_sec: model_entry
                .as_ref()
                .and_then(|m| m.historical_tokens_per_sec),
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

    async fn build_peer_candidate(
        &self,
        model: &str,
        peer: &crate::control::NodeInfo,
    ) -> Result<NodeCandidate> {
        let hw = peer.hardware.clone().unwrap_or_default();
        let (vram_total, vram_used) = largest_gpu(&hw);
        let available = vram_total.saturating_sub(vram_used);

        let (model_entry, loaded) = {
            let reg = self.swarm.registry();
            let guard = reg.read().unwrap();
            (
                guard.get(model).cloned(),
                guard.is_loaded_on(model, &peer.node_id),
            )
        };
        let model_mem = model_entry
            .as_ref()
            .and_then(|m| m.memory_requirement_bytes);
        let fits = model_mem.is_none_or(|m| m <= available);

        let active_metrics = peer.active_link_metrics();
        let latency_ms = active_metrics
            .and_then(|m| m.rtt_ms)
            .or_else(|| peer.link.as_ref().map(|l| l.latency_ms));
        let bandwidth_mbps = active_metrics.and_then(|m| m.throughput_mbps).or_else(|| {
            peer.link
                .as_ref()
                .map(|l| l.bandwidth_mbps)
                .filter(|b| *b > 0.0)
        });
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
            historical_tokens_per_sec: model_entry
                .as_ref()
                .and_then(|m| m.historical_tokens_per_sec),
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
        .max_by_key(|g| {
            g.vram_total_bytes
                .unwrap_or(0)
                .saturating_sub(g.vram_used_bytes.unwrap_or(0))
        })
        .map(|g| {
            (
                g.vram_total_bytes.unwrap_or(0),
                g.vram_used_bytes.unwrap_or(0),
            )
        })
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

    fn swarm_with_proxy(
        inference_port: u16,
        proxy_via_gateway: bool,
    ) -> (
        Arc<crate::control::SwarmControl>,
        Arc<crate::control::scheduler::SchedulingEngine>,
    ) {
        use crate::control::SwarmControl;
        use crate::control::scheduler::SchedulingEngine;
        use crate::control::vram_broker::VramBroker;
        use crate::registry::ModelRegistry;
        use crate::store::Store;
        let mut config = crate::config::Config::default();
        config.node.inference_port = inference_port;
        config.gateway.proxy_via_gateway = proxy_via_gateway;
        config.scheduling.warm_wait_window_ms = 20;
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

    fn swarm_with(
        inference_port: u16,
    ) -> (
        Arc<crate::control::SwarmControl>,
        Arc<crate::control::scheduler::SchedulingEngine>,
    ) {
        swarm_with_proxy(inference_port, false)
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
        assert!(
            target.inference_addr.ends_with(":2234"),
            "{}",
            target.inference_addr
        );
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
        let target = router
            .route("remote")
            .await
            .unwrap()
            .expect("peer is under the limit");
        assert_eq!(target.inference_addr, "http://10.0.0.8:2234");
        assert!(!target.via_gateway);
    }

    #[tokio::test]
    async fn gateway_proxy_mode_routes_through_8080_and_enforces_affinity_drain_floor_and_breaker()
    {
        use crate::discovery::{DiscoveryEvent, PeerInfo};
        use crate::hardware::traits::{GpuInfo, GpuVendor, HardwareSnapshot};
        let (swarm, scheduler) = swarm_with_proxy(1234, true);
        let self_id = swarm.identity();
        // Put local node in draining so we test remote peers cleanly.
        swarm.set_draining(self_id, true);

        let peer_a = NodeId::from_bytes([11u8; 32]);
        let peer_b = NodeId::from_bytes([12u8; 32]);
        for (id, ip, name) in [
            (peer_a, "100.64.0.11", "peer-a"),
            (peer_b, "100.64.0.12", "peer-b"),
        ] {
            swarm.handle_discovery_event(DiscoveryEvent::PeerDiscovered(PeerInfo {
                node_id: id,
                name: name.into(),
                address: ip.parse().unwrap(),
                api_port: 8080,
                models: vec!["qwen-32b".into()],
                gpu_vendor: Some("nvidia".into()),
                vram_total_bytes: Some(16_000_000_000),
                vram_used_bytes: Some(2_000_000_000),
                rpc_port: 0,
                inference_port: 1234,
                sig: format!("sig-{name}"),
                last_seen: std::time::Instant::now(),
                source: crate::link::DiscoverySource::Tailscale,
                interface: Some("tailscale0".into()),
                network_type: crate::discovery::NetworkType::Virtual,
            }));
            swarm.set_trust(id, crate::identity::TrustState::Trusted);
            swarm.set_connection_state(id, crate::control::ConnectionState::Connected);
        }

        // Make peer_a warm in VRAM, peer_b cold.
        swarm.registry().write().unwrap().set_load_state(
            "qwen-32b",
            peer_a,
            crate::registry::LoadState::Loaded,
        );

        let router = Router::new(Arc::clone(&swarm), Arc::clone(&scheduler));

        // 1. First turn with sticky affinity key routes to warm peer_a via :8080.
        let t1 = router
            .route_with_options(
                "qwen-32b",
                RouteOptions {
                    affinity_key: Some("sess-1".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t1.node_id, peer_a);
        assert!(t1.via_gateway);
        assert_eq!(t1.inference_addr, "http://100.64.0.11:8080");
        assert!(!t1.affinity_hit);

        // 2. Second turn hits sticky KV-cache affinity on peer_a.
        let t2 = router
            .route_with_options(
                "qwen-32b",
                RouteOptions {
                    affinity_key: Some("sess-1".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t2.node_id, peer_a);
        assert!(t2.affinity_hit);

        // 3. Draining peer_a breaks affinity and routes to peer_b.
        swarm.set_draining(peer_a, true);
        let t3 = router
            .route_with_options(
                "qwen-32b",
                RouteOptions {
                    affinity_key: Some("sess-1".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(t3.node_id, peer_b);
        assert!(!t3.affinity_hit);

        // 4. Circuit breaker trips on peer_b after 3 consecutive failures -> no eligible node.
        for _ in 0..3 {
            swarm.record_failure(peer_b);
        }
        assert!(swarm.node_info(&peer_b).unwrap().circuit_open);
        assert!(
            router
                .route_with_options("qwen-32b", RouteOptions::default())
                .await
                .unwrap()
                .is_none()
        );

        // 5. Recovery restores peer_b, but breaching VRAM floor (free < 15%/1536MB) blocks cold load.
        swarm.record_recovery(peer_b);
        swarm.update_hardware(
            peer_b,
            HardwareSnapshot {
                gpus: vec![GpuInfo {
                    index: 0,
                    vendor: GpuVendor::Nvidia,
                    vram_total_bytes: Some(16 * 1024 * 1024 * 1024),
                    vram_used_bytes: Some(15 * 1024 * 1024 * 1024), // 1024 MB free < 15% (2457 MB)
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        assert!(
            router
                .route_with_options("qwen-32b", RouteOptions::default())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn link_penalty_applies_to_relayed_peers_and_never_to_the_local_node() {
        use crate::discovery::{DiscoveryEvent, PeerInfo};
        let (swarm, scheduler) = swarm_with(1234);
        let peer = NodeId::from_bytes([31u8; 32]);
        swarm.handle_discovery_event(DiscoveryEvent::PeerDiscovered(PeerInfo {
            node_id: peer,
            name: "relay-peer".into(),
            address: "100.64.0.31".parse().unwrap(),
            api_port: 8080,
            models: vec!["qwen-32b".into()],
            gpu_vendor: Some("nvidia".into()),
            vram_total_bytes: Some(16_000_000_000),
            vram_used_bytes: Some(2_000_000_000),
            rpc_port: 0,
            inference_port: 1234,
            sig: "sig-relay".into(),
            last_seen: std::time::Instant::now(),
            source: crate::link::DiscoverySource::Tailscale,
            interface: Some("tailscale0".into()),
            network_type: crate::discovery::NetworkType::Virtual,
        }));
        swarm.set_trust(peer, crate::identity::TrustState::Trusted);
        swarm.set_connection_state(peer, crate::control::ConnectionState::Connected);
        swarm.update_tailscale_link_meta(peer, "relay".into(), Some(320.0));

        let router = Router::new(Arc::clone(&swarm), scheduler);
        let relayed = router.link_penalty(&peer, true);
        assert!(
            relayed.penalty > 0.0,
            "a relayed peer must carry a penalty: {relayed:?}"
        );
        let why = relayed
            .reason
            .clone()
            .expect("the penalty states its reason");
        assert!(why.contains("relay"), "{why}");
        assert!(why.contains("rtt"), "{why}");

        // A streaming request is penalized more than a batch request.
        let batch = router.link_penalty(&peer, false);
        assert!(relayed.penalty > batch.penalty, "{relayed:?} vs {batch:?}");

        // The local node is never penalized for a link it does not use.
        let local = router.link_penalty(&swarm.identity(), true);
        assert_eq!(local.penalty, 0.0);
        assert!(local.reason.is_none());
    }

    #[tokio::test]
    async fn a_sticky_pin_survives_a_better_link_on_another_peer() {
        use crate::discovery::{DiscoveryEvent, PeerInfo};
        let (swarm, scheduler) = swarm_with_proxy(1234, true);
        swarm.set_draining(swarm.identity(), true);

        let pinned = NodeId::from_bytes([41u8; 32]);
        let better = NodeId::from_bytes([42u8; 32]);
        for (id, ip, name, path, rtt) in [
            (pinned, "100.64.0.41", "pinned-relay", "relay", 300.0_f64),
            (better, "100.64.0.42", "direct-fast", "direct", 8.0_f64),
        ] {
            swarm.handle_discovery_event(DiscoveryEvent::PeerDiscovered(PeerInfo {
                node_id: id,
                name: name.into(),
                address: ip.parse().unwrap(),
                api_port: 8080,
                models: vec!["qwen-32b".into()],
                gpu_vendor: Some("nvidia".into()),
                vram_total_bytes: Some(16_000_000_000),
                vram_used_bytes: Some(2_000_000_000),
                rpc_port: 0,
                inference_port: 1234,
                sig: format!("sig-{name}"),
                last_seen: std::time::Instant::now(),
                source: crate::link::DiscoverySource::Tailscale,
                interface: Some("tailscale0".into()),
                network_type: crate::discovery::NetworkType::Virtual,
            }));
            swarm.set_trust(id, crate::identity::TrustState::Trusted);
            swarm.set_connection_state(id, crate::control::ConnectionState::Connected);
            swarm.registry().write().unwrap().set_load_state(
                "qwen-32b",
                id,
                crate::registry::LoadState::Loaded,
            );
            swarm.update_tailscale_link_meta(id, path.into(), Some(rtt));
        }

        let router = Router::new(Arc::clone(&swarm), Arc::clone(&scheduler));
        router.set_affinity("sess-pin".into(), pinned, "qwen-32b".into());

        let t = router
            .route_with_options(
                "qwen-32b",
                RouteOptions {
                    affinity_key: Some("sess-pin".into()),
                    interactive: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .expect("the pinned relay peer still serves");
        assert_eq!(t.node_id, pinned);
        assert!(t.affinity_hit);
        assert!(
            t.link_penalty
                .as_deref()
                .is_some_and(|why| why.contains("relay")),
            "the pin reports why its link was penalized: {:?}",
            t.link_penalty
        );

        // A direct peer wins again once the pin is released.
        router.clear_affinity_for_node(&pinned);
        let t2 = router
            .route_with_options(
                "qwen-32b",
                RouteOptions {
                    interactive: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .expect("a peer is available");
        assert_eq!(t2.node_id, better);
    }

    #[tokio::test]
    async fn busy_warm_node_wakes_immediately_when_guard_drops() {
        use crate::discovery::{DiscoveryEvent, PeerInfo};
        let (swarm, scheduler) = swarm_with_proxy(1234, true);
        let self_id = swarm.identity();
        swarm.set_draining(self_id, true);

        let warm_peer = NodeId::from_bytes([21u8; 32]);
        let cold_peer = NodeId::from_bytes([22u8; 32]);
        for (id, ip, name) in [
            (warm_peer, "100.64.0.21", "warm"),
            (cold_peer, "100.64.0.22", "cold"),
        ] {
            swarm.handle_discovery_event(DiscoveryEvent::PeerDiscovered(PeerInfo {
                node_id: id,
                name: name.into(),
                address: ip.parse().unwrap(),
                api_port: 8080,
                models: vec!["qwen-32b".into()],
                gpu_vendor: Some("nvidia".into()),
                vram_total_bytes: Some(16_000_000_000),
                vram_used_bytes: Some(2_000_000_000),
                rpc_port: 0,
                inference_port: 1234,
                sig: format!("sig-{name}"),
                last_seen: std::time::Instant::now(),
                source: crate::link::DiscoverySource::Tailscale,
                interface: Some("tailscale0".into()),
                network_type: crate::discovery::NetworkType::Virtual,
            }));
            swarm.set_trust(id, crate::identity::TrustState::Trusted);
            swarm.set_connection_state(id, crate::control::ConnectionState::Connected);
        }
        swarm.registry().write().unwrap().set_load_state(
            "qwen-32b",
            warm_peer,
            crate::registry::LoadState::Loaded,
        );

        let router = Router::new(Arc::clone(&swarm), scheduler);
        let guard = swarm
            .vram_broker()
            .acquire_request_guard(warm_peer, "qwen-32b".into());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(guard);
        });

        let started = Instant::now();
        let target = router
            .route_with_options("qwen-32b", RouteOptions::default())
            .await
            .unwrap()
            .expect("warm node should wake and serve");
        assert_eq!(target.node_id, warm_peer);
        assert!(target.warm);
        assert!(
            started.elapsed() < Duration::from_millis(1000),
            "should wake up without sleeping the full wait window: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn concurrent_route_and_reserve_never_exceeds_node_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (swarm, scheduler) = swarm_with(1234);
        scheduler.set_concurrency_limit(2);
        let id = swarm.identity();
        let mut entry = crate::registry::ModelEntry::new("m-conc".into(), "m-conc".into());
        entry.host_node = Some(id);
        swarm.registry().write().unwrap().upsert(entry);
        let router = Arc::new(Router::new(Arc::clone(&swarm), Arc::clone(&scheduler)));

        let max_observed = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let r = Arc::clone(&router);
            let s = Arc::clone(&swarm);
            let max_obs = Arc::clone(&max_observed);
            handles.push(tokio::spawn(async move {
                let res = r
                    .route_and_reserve(
                        "m-conc",
                        RouteOptions {
                            allow_cold_wait: false,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
                if let Some((_target, _guard)) = res {
                    let depth = s.vram_broker().in_flight_count(id) as usize;
                    max_obs.fetch_max(depth, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert!(max_observed.load(Ordering::SeqCst) <= 2);
        assert_eq!(swarm.vram_broker().in_flight_count(id), 0);
    }
}
