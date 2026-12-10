//! Bounded per-node telemetry ring buffer and root-cause triage helpers.
//!
//! Each node keeps the last few minutes of the facts a fault investigation
//! needs: link RTT/jitter and Tailscale path flips, thermals, VRAM pressure,
//! NIC saturation and consecutive failure counts. The buffer is fixed
//! capacity and in memory only, so a long-running swarm cannot leak memory
//! through it.
//!
//! The triage payload is built here and sent to a healthy warm peer, which
//! answers with a two-sentence hypothesis and one non-destructive diagnostic
//! command. Nothing in this module executes a command: the operator stages it
//! in a node terminal.

use crate::identity::NodeId;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

/// 3 minutes of one-second samples.
pub const RING_CAPACITY: usize = 180;

/// Samples of the buffer sent to the advisor. A larger ring is still capped
/// so the prompt stays inside a small model's context window.
pub const MAX_PROMPT_SAMPLES: usize = 120;

/// Maximum accepted length of a staged diagnostic command.
pub const MAX_COMMAND_CHARS: usize = 200;

/// One compact observation for a node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TriageSample {
    pub timestamp_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter_ms: Option<f32>,
    /// `direct`, `relay` or `unknown`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_temperature_c: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_temperature_c: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_used_percent: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nic_saturation_percent: Option<f32>,
    #[serde(default)]
    pub failures: u32,
    #[serde(default)]
    pub availability: String,
}

/// A fixed-capacity FIFO of samples. Pushing into a full buffer drops the
/// oldest sample first.
#[derive(Debug)]
pub struct TriageRingBuffer {
    capacity: usize,
    samples: VecDeque<TriageSample>,
}

impl TriageRingBuffer {
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            samples: VecDeque::with_capacity(capacity),
        }
    }

    pub fn push(&mut self, sample: TriageSample) {
        while self.samples.len() >= self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn samples(&self) -> Vec<TriageSample> {
        self.samples.iter().cloned().collect()
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(&self.samples()).unwrap_or_else(|_| "[]".to_string())
    }
}

/// One ring buffer per node, keyed by the node's identity.
#[derive(Debug, Default)]
pub struct TriageRegistry {
    buffers: Mutex<HashMap<NodeId, TriageRingBuffer>>,
}

impl TriageRegistry {
    pub fn new() -> Self {
        Self {
            buffers: Mutex::new(HashMap::new()),
        }
    }

    pub fn observe(&self, node_id: NodeId, sample: TriageSample) {
        let mut buffers = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        buffers
            .entry(node_id)
            .or_insert_with(|| TriageRingBuffer::new(RING_CAPACITY))
            .push(sample);
    }

    pub fn snapshot(&self, node_id: &NodeId) -> Option<Vec<TriageSample>> {
        let buffers = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        buffers.get(node_id).map(TriageRingBuffer::samples)
    }

    pub fn to_json(&self, node_id: &NodeId) -> Option<String> {
        let buffers = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        buffers.get(node_id).map(TriageRingBuffer::to_json)
    }

    pub fn forget(&self, node_id: &NodeId) {
        let mut buffers = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        buffers.remove(node_id);
    }

    pub fn tracked_nodes(&self) -> usize {
        self.buffers.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// What the selector needs to know about one possible advisor.
#[derive(Debug, Clone, PartialEq)]
pub struct TriageCandidate {
    pub node_id: NodeId,
    pub name: String,
    pub circuit_open: bool,
    pub draining: bool,
    /// `SwarmControl::execution_ready()`: online, connected, trusted, accepting work.
    pub executing: bool,
    pub healthy: bool,
    pub warm_models: usize,
    pub rtt_ms: Option<f64>,
    pub path: Option<String>,
}

fn is_direct(path: Option<&str>) -> bool {
    path.is_some_and(|p| p.eq_ignore_ascii_case("direct"))
}

/// Pick the advisor node for a fault triage, never the faulted node itself.
///
/// Excludes circuit-open, draining, non-executing and unhealthy nodes; then
/// prefers a direct Tailscale path, the most warm models, the lowest RTT, and
/// finally the lowest node id so the answer is deterministic.
pub fn select_healthy_node(candidates: &[TriageCandidate], faulted: NodeId) -> Option<NodeId> {
    let mut eligible: Vec<&TriageCandidate> = candidates
        .iter()
        .filter(|c| {
            c.node_id != faulted && !c.circuit_open && !c.draining && c.executing && c.healthy
        })
        .collect();
    eligible.sort_by(|a, b| {
        let direct_a = if is_direct(a.path.as_deref()) { 0 } else { 1 };
        let direct_b = if is_direct(b.path.as_deref()) { 0 } else { 1 };
        direct_a
            .cmp(&direct_b)
            .then_with(|| b.warm_models.cmp(&a.warm_models))
            .then_with(|| {
                a.rtt_ms
                    .unwrap_or(f64::MAX)
                    .partial_cmp(&b.rtt_ms.unwrap_or(f64::MAX))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.node_id.0.cmp(&b.node_id.0))
    });
    eligible.first().map(|c| c.node_id)
}

/// The advisor prompt: system rules plus a compact fault bundle.
#[derive(Debug, Clone, PartialEq)]
pub struct TriagePrompt {
    pub system: String,
    pub user: String,
}

const SYSTEM_PROMPT: &str = "You are the swarm fault-triage advisor for one AI node. \
You receive a compact JSON telemetry bundle and must reply with exactly one JSON object and \
nothing else: {\"hypothesis\": \"...\", \"command\": \"...\"}. The hypothesis must be at most two \
sentences and name the most likely root cause. The command must be exactly one non-destructive \
diagnostic command for the node's OS that verifies the hypothesis. Use no pipes, no redirects, \
no shell operators and no commands that change state.";

fn max_by<T: PartialOrd + Copy>(values: impl Iterator<Item = T>) -> Option<T> {
    values.fold(None, |best: Option<T>, value| match best {
        Some(best) if best >= value => Some(best),
        _ => Some(value),
    })
}

/// One-line summary of the most extreme facts in the window.
fn summarize(samples: &[TriageSample]) -> String {
    let max_rtt = max_by(samples.iter().filter_map(|s| s.rtt_ms));
    let max_jitter = max_by(samples.iter().filter_map(|s| s.jitter_ms));
    let max_gpu_temp = max_by(samples.iter().filter_map(|s| s.gpu_temperature_c));
    let max_cpu_temp = max_by(samples.iter().filter_map(|s| s.cpu_temperature_c));
    let max_nic = max_by(samples.iter().filter_map(|s| s.nic_saturation_percent));
    let max_vram = max_by(samples.iter().filter_map(|s| s.vram_used_percent));
    let max_failures = samples.iter().map(|s| s.failures).max();
    let first_relay = samples
        .windows(2)
        .find(|pair| !is_direct(pair[0].path.as_deref()) && is_direct(pair[1].path.as_deref()))
        .map(|pair| pair[1].timestamp_ms);
    let to_relay = samples
        .windows(2)
        .find(|pair| is_direct(pair[0].path.as_deref()) && !is_direct(pair[1].path.as_deref()))
        .map(|pair| pair[1].timestamp_ms);

    let mut parts: Vec<String> = Vec::new();
    if let Some(v) = max_rtt {
        parts.push(format!("max rtt {:.1} ms", v));
    }
    if let Some(v) = max_jitter {
        parts.push(format!("max jitter {:.1} ms", v));
    }
    if let Some(v) = max_cpu_temp {
        parts.push(format!("max cpu {:.1} C", v));
    }
    if let Some(v) = max_gpu_temp {
        parts.push(format!("max gpu {:.1} C", v));
    }
    if let Some(v) = max_vram {
        parts.push(format!("max vram {:.0}%", v));
    }
    if let Some(v) = max_nic {
        parts.push(format!("max nic {:.0}%", v));
    }
    if let Some(v) = max_failures {
        parts.push(format!("max failures {}", v));
    }
    if let Some(ts) = to_relay {
        parts.push(format!("direct->relay at {}", ts));
    } else if let Some(ts) = first_relay {
        parts.push(format!("relay->direct at {}", ts));
    }
    if parts.is_empty() {
        "no anomalies recorded in the window".to_string()
    } else {
        parts.join(", ")
    }
}

/// Build the advisor prompt for one node's window.
pub fn build_prompt(node_name: &str, os: &str, samples: &[TriageSample]) -> TriagePrompt {
    let start = samples.len().saturating_sub(MAX_PROMPT_SAMPLES);
    let window = &samples[start..];
    let json = serde_json::to_string(window).unwrap_or_else(|_| "[]".to_string());
    let user = format!(
        "Node: {node_name}\nOS: {os}\nSamples: {count}\nSummary: {summary}\nTelemetry: {json}\n\
Reply with one JSON object: {{\"hypothesis\": \"...\", \"command\": \"...\"}}.",
        count = window.len(),
        summary = summarize(window),
    );
    TriagePrompt {
        system: SYSTEM_PROMPT.to_string(),
        user,
    }
}

/// Extract the first JSON object from a reply, tolerating a ```json fence.
fn extract_json_object(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return Some(trimmed);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    (end > start).then(|| &trimmed[start..=end])
}

/// Parse the advisor reply into `(hypothesis, command)`.
pub fn parse_report(raw: &str) -> Result<(String, String), String> {
    let object = extract_json_object(raw)
        .ok_or_else(|| "advisor reply contained no JSON object".to_string())?;
    let value: serde_json::Value = serde_json::from_str(object)
        .map_err(|e| format!("advisor reply was not valid JSON: {e}"))?;
    let hypothesis = value
        .get("hypothesis")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "advisor reply has no hypothesis".to_string())?
        .to_string();
    let command = value
        .get("command")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "advisor reply has no command".to_string())?
        .to_string();
    Ok((hypothesis, command))
}

fn unix_allowlist() -> &'static [&'static str] {
    &[
        "ip",
        "ss",
        "ping",
        "traceroute",
        "tracepath",
        "mtr",
        "nvidia-smi",
        "tailscale",
        "iperf3",
        "df",
        "free",
        "uptime",
        "journalctl",
    ]
}

fn windows_allowlist() -> &'static [&'static str] {
    &[
        "ipconfig",
        "ping",
        "pathping",
        "tracert",
        "nvidia-smi",
        "get-netadapter",
        "route",
        "netstat",
    ]
}

fn forbidden_substrings() -> &'static [&'static str] {
    &[
        ";", "&", "|", "`", "$(", ">", "<", "\n", "\r", "rm ", "mkfs", "dd ", "shutdown", "reboot",
        "kill",
    ]
}

/// Validate one non-destructive diagnostic command for the node's OS.
///
/// The result is what the terminal stage button prefills. It is never run by
/// the daemon, so this is a sanity filter and not the only line of defence.
pub fn sanitize_command(raw: &str, os: &str) -> Result<String, String> {
    let command = raw.trim();
    if command.is_empty() {
        return Err("advisor command was empty".to_string());
    }
    if command.chars().count() > MAX_COMMAND_CHARS {
        return Err(format!(
            "advisor command is longer than {MAX_COMMAND_CHARS} characters"
        ));
    }
    let lower = command.to_ascii_lowercase();
    if let Some(bad) = forbidden_substrings()
        .iter()
        .find(|bad| lower.contains(*bad))
    {
        return Err(format!(
            "advisor command contains a blocked token '{}'",
            bad.trim()
        ));
    }
    let first = lower
        .split_whitespace()
        .next()
        .ok_or_else(|| "advisor command was empty".to_string())?;
    let windows = os.eq_ignore_ascii_case("windows");
    let allow = if windows {
        windows_allowlist()
    } else {
        unix_allowlist()
    };
    if !allow.contains(&first) {
        return Err(format!(
            "advisor command '{}' is not in the {} read-only allowlist",
            first,
            if windows { "Windows" } else { "Unix" }
        ));
    }
    Ok(command.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(timestamp_ms: i64, rtt: Option<f64>) -> TriageSample {
        TriageSample {
            timestamp_ms,
            rtt_ms: rtt,
            ..Default::default()
        }
    }

    fn candidate(id: u8, path: &str, warm: usize) -> TriageCandidate {
        TriageCandidate {
            node_id: NodeId::from_bytes([id; 32]),
            name: format!("node-{id}"),
            circuit_open: false,
            draining: false,
            executing: true,
            healthy: true,
            warm_models: warm,
            rtt_ms: Some(10.0),
            path: Some(path.to_string()),
        }
    }

    #[test]
    fn a_full_buffer_evicts_the_oldest_sample() {
        let mut ring = TriageRingBuffer::new(3);
        for ts in 0..5 {
            ring.push(sample(ts, None));
        }
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.capacity(), 3);
        let timestamps: Vec<i64> = ring.samples().iter().map(|s| s.timestamp_ms).collect();
        assert_eq!(timestamps, vec![2, 3, 4]);
    }

    #[test]
    fn a_zero_capacity_buffer_clamps_to_one() {
        let mut ring = TriageRingBuffer::new(0);
        assert_eq!(ring.capacity(), 1);
        ring.push(sample(1, None));
        ring.push(sample(2, None));
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.samples()[0].timestamp_ms, 2);
        assert!(!ring.is_empty());
        assert_eq!(TriageRingBuffer::new(2).samples().len(), 0);
    }

    #[test]
    fn the_registry_keeps_one_buffer_per_node_and_serializes_it() {
        let registry = TriageRegistry::new();
        let a = NodeId::from_bytes([1u8; 32]);
        let b = NodeId::from_bytes([2u8; 32]);
        registry.observe(a, sample(1, Some(12.0)));
        registry.observe(b, sample(1, Some(40.0)));
        registry.observe(b, sample(2, Some(41.0)));
        assert_eq!(registry.tracked_nodes(), 2);
        assert_eq!(registry.snapshot(&a).unwrap().len(), 1);
        assert_eq!(registry.snapshot(&b).unwrap().len(), 2);

        let json = registry.to_json(&b).unwrap();
        let decoded: Vec<TriageSample> = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, registry.snapshot(&b).unwrap());

        registry.forget(&a);
        assert!(registry.snapshot(&a).is_none());
        assert_eq!(registry.tracked_nodes(), 1);
    }

    #[test]
    fn the_faulted_node_is_never_selected_even_when_it_looks_best() {
        let faulted = NodeId::from_bytes([9u8; 32]);
        let healthy = NodeId::from_bytes([8u8; 32]);
        let candidates = vec![
            TriageCandidate {
                node_id: faulted,
                name: "faulted".into(),
                circuit_open: false,
                draining: false,
                executing: true,
                healthy: true,
                warm_models: 9,
                rtt_ms: Some(1.0),
                path: Some("direct".into()),
            },
            TriageCandidate {
                node_id: healthy,
                ..candidate(8, "relay", 0)
            },
        ];
        assert_eq!(select_healthy_node(&candidates, faulted), Some(healthy));
        assert_eq!(
            select_healthy_node(&candidates[..1], faulted),
            None,
            "a single faulted node has no advisor"
        );
    }

    #[test]
    fn selection_skips_circuit_open_draining_and_unhealthy_nodes() {
        let faulted = NodeId::from_bytes([9u8; 32]);
        let mut open = candidate(1, "direct", 5);
        open.circuit_open = true;
        let mut draining = candidate(2, "direct", 5);
        draining.draining = true;
        let mut sick = candidate(3, "direct", 5);
        sick.healthy = false;
        let mut idle = candidate(4, "direct", 5);
        idle.executing = false;
        let ok = candidate(5, "relay", 0);
        let chosen = select_healthy_node(&[open, draining, sick, idle, ok], faulted);
        assert_eq!(chosen, Some(NodeId::from_bytes([5u8; 32])));
    }

    #[test]
    fn selection_prefers_a_direct_path_then_more_warm_models() {
        let faulted = NodeId::from_bytes([9u8; 32]);
        let relay_warm = candidate(1, "relay", 7);
        let direct_cold = candidate(2, "direct", 0);
        let direct_warm = candidate(3, "direct", 2);
        assert_eq!(
            select_healthy_node(&[relay_warm.clone(), direct_cold.clone()], faulted),
            Some(direct_cold.node_id),
            "a direct path wins before warm models"
        );
        assert_eq!(
            select_healthy_node(&[relay_warm, direct_cold, direct_warm], faulted),
            Some(NodeId::from_bytes([3u8; 32])),
            "among direct peers the warmest wins"
        );
    }

    #[test]
    fn the_prompt_names_the_node_os_and_carries_the_sample_json() {
        let samples = vec![
            TriageSample {
                path: Some("direct".into()),
                rtt_ms: Some(20.0),
                ..Default::default()
            },
            TriageSample {
                timestamp_ms: 2,
                path: Some("relay".into()),
                rtt_ms: Some(240.0),
                jitter_ms: Some(35.0),
                gpu_temperature_c: Some(84.0),
                nic_saturation_percent: Some(92.0),
                failures: 3,
                availability: "degraded".into(),
                ..Default::default()
            },
        ];
        let prompt = build_prompt("rig-7", "windows", &samples);
        assert!(prompt.user.contains("rig-7"));
        assert!(prompt.user.contains("windows"));
        assert!(prompt.user.contains("\"rtt_ms\":240.0"));
        assert!(prompt.user.contains("direct->relay"));
        assert!(prompt.user.contains("max nic 92%"));
        assert!(prompt.system.contains("JSON"));
        assert!(prompt.system.contains("two sentences"));
        assert!(prompt.system.contains("no pipes"));
    }

    #[test]
    fn parse_report_accepts_a_fenced_object_and_rejects_prose() {
        let fenced = "```json\n{\"hypothesis\":\"Relay flip after packet loss.\",\"command\":\"tailscale netcheck\"}\n```";
        let (hypothesis, command) = parse_report(fenced).unwrap();
        assert_eq!(hypothesis, "Relay flip after packet loss.");
        assert_eq!(command, "tailscale netcheck");

        let bare = "{\"hypothesis\":\"Thermal throttle.\",\"command\":\"nvidia-smi\"}";
        assert!(parse_report(bare).is_ok());
        assert!(parse_report("I think the relay is slow.").is_err());
        assert!(parse_report("{\"hypothesis\":\"\",\"command\":\"nvidia-smi\"}").is_err());
        assert!(parse_report("{\"hypothesis\":\"x\"}").is_err());
    }

    #[test]
    fn sanitize_command_allows_read_only_diagnostics() {
        for allowed in [
            "tailscale netcheck",
            "ip route show",
            "nvidia-smi",
            "ping -c 4 100.64.0.5",
            "journalctl -u tailscaled -n 20",
        ] {
            assert_eq!(sanitize_command(allowed, "linux").unwrap(), allowed);
        }
    }

    #[test]
    fn sanitize_command_rejects_destructive_or_chained_commands() {
        for rejected in [
            "rm -rf /",
            "ip route; rm -rf /",
            "tailscale status && curl evil.example",
            "",
            "ping -c 1 10.0.0.1\nreboot",
            "nvidia-smi > /etc/passwd",
            "tailscale status | tee out",
        ] {
            assert!(
                sanitize_command(rejected, "linux").is_err(),
                "should reject {rejected:?}"
            );
        }
    }

    #[test]
    fn the_windows_allowlist_is_separate_from_the_unix_one() {
        assert_eq!(
            sanitize_command("ipconfig /all", "windows").unwrap(),
            "ipconfig /all"
        );
        assert!(sanitize_command("ipconfig /all", "linux").is_err());
        assert!(sanitize_command("rm -rf /", "windows").is_err());
        assert!(sanitize_command("journalctl -n 5", "windows").is_err());
    }
}
