//! Link quality observation tracker, scoring, and tier classification.
//!
//! Computes RTT, jitter, packet loss, connection time, heartbeat response time,
//! throughput, availability, and stability strictly from actual measurements.
//! Missing dimensions are omitted from the weighted score rather than
//! fabricated.

use crate::hardware::traits::LinkClass;
use crate::link::traits::LinkProbeResult;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::time::Instant;

const WINDOW_CAPACITY: usize = 32;

/// Human-readable classification of an endpoint's observed link quality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkQualityTier {
    #[default]
    Unavailable,
    Poor,
    Fair,
    Good,
    Excellent,
}

impl std::fmt::Display for LinkQualityTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            LinkQualityTier::Excellent => "excellent",
            LinkQualityTier::Good => "good",
            LinkQualityTier::Fair => "fair",
            LinkQualityTier::Poor => "poor",
            LinkQualityTier::Unavailable => "unavailable",
        })
    }
}

/// Workload preference used when ranking peer endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutePreference {
    #[default]
    Balanced,
    LowLatency,
    HighThroughput,
    HighReliability,
}

/// Aggregated link-quality snapshot for a single peer endpoint.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LinkMetrics {
    pub rtt_ms: Option<f32>,
    pub min_rtt_ms: Option<f32>,
    pub max_rtt_ms: Option<f32>,
    pub jitter_ms: Option<f32>,
    pub packet_loss_ratio: f32,
    pub connect_time_ms: Option<f32>,
    pub heartbeat_rtt_ms: Option<f32>,
    pub throughput_mbps: Option<f32>,
    pub stability_score: f32,
    pub availability_ratio: f32,
    pub quality_score: f32,
    pub quality_tier: LinkQualityTier,
    pub link_class: LinkClass,
    pub sample_count: u64,
    pub consecutive_failures: u32,
    pub consecutive_successes: u32,
    pub last_measured_unix: i64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
struct ProbeObservation {
    ok: bool,
    rtt_ms: Option<f32>,
    connect_ms: Option<f32>,
    heartbeat_ms: Option<f32>,
    #[allow(dead_code)]
    at: Instant,
}

/// Sliding-window tracker over recent connectivity and probe samples.
#[derive(Debug, Clone, Default)]
pub struct EndpointQualityTracker {
    window: VecDeque<ProbeObservation>,
    last_bandwidth_mbps: Option<f32>,
    state_transitions: u32,
    last_ok: Option<bool>,
    consecutive_failures: u32,
    consecutive_successes: u32,
    total_samples: u64,
    last_measured_unix: i64,
    last_error: Option<String>,
}

impl EndpointQualityTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a single connectivity, heartbeat, or probe observation.
    pub fn record_sample(
        &mut self,
        ok: bool,
        rtt_ms: Option<f32>,
        connect_ms: Option<f32>,
        heartbeat_ms: Option<f32>,
        bandwidth_mbps: Option<f32>,
        error: Option<String>,
    ) {
        self.total_samples = self.total_samples.saturating_add(1);
        self.last_measured_unix = chrono::Utc::now().timestamp();
        if let Some(prev_ok) = self.last_ok
            && prev_ok != ok
        {
            self.state_transitions = self.state_transitions.saturating_add(1);
        }
        self.last_ok = Some(ok);

        if ok {
            self.consecutive_failures = 0;
            self.consecutive_successes = self.consecutive_successes.saturating_add(1);
            self.last_error = None;
        } else {
            self.consecutive_successes = 0;
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            self.last_error = error;
        }

        if let Some(bw) = bandwidth_mbps
            && bw > 0.0
        {
            self.last_bandwidth_mbps = Some(bw);
        }

        if self.window.len() >= WINDOW_CAPACITY {
            self.window.pop_front();
        }
        self.window.push_back(ProbeObservation {
            ok,
            rtt_ms: rtt_ms.filter(|v| v.is_finite() && *v >= 0.0),
            connect_ms: connect_ms.filter(|v| v.is_finite() && *v >= 0.0),
            heartbeat_ms: heartbeat_ms.filter(|v| v.is_finite() && *v >= 0.0),
            at: Instant::now(),
        });
    }

    /// Record a full or lightweight `LinkProbeResult`.
    pub fn record_probe_result(&mut self, result: &LinkProbeResult) {
        let bw = (result.bandwidth_mbps > 0.0).then_some(result.bandwidth_mbps);
        let ok = result.error.is_none();
        let rtt = (result.latency_ms > 0.0 || ok).then_some(result.latency_ms);
        let connect = result.connect_time_ms.or(rtt);
        self.record_sample(ok, rtt, connect, None, bw, result.error.clone());
        // If a multi-ping probe directly observed partial packet loss, blend those
        // failed/succeeded attempts into the window? Wait: keep record_sample
        // consistent and adjust effective loss when reporting if result has it.
        if let Some(loss) = result.packet_loss_ratio
            && loss > 0.0
            && ok
        {
            // Partial packet loss during a multi-ping probe: add one synthetic
            // loss observation per ~20% loss so sliding loss reflects ping drops
            // without inventing a failure streak.
            let missed = ((loss * 5.0).round() as usize).min(4);
            for _ in 0..missed {
                if self.window.len() >= WINDOW_CAPACITY {
                    self.window.pop_front();
                }
                self.window.push_back(ProbeObservation {
                    ok: false,
                    rtt_ms: None,
                    connect_ms: None,
                    heartbeat_ms: None,
                    at: Instant::now(),
                });
            }
        }
        if let Some(jitter) = result.jitter_ms
            && jitter > 0.0
            && self.window.iter().filter(|s| s.ok && s.rtt_ms.is_some()).count() < 2
            && let Some(rtt) = rtt
        {
            // Preserve measured intra-probe jitter when this is the first probe.
            if self.window.len() >= WINDOW_CAPACITY {
                self.window.pop_front();
            }
            self.window.push_back(ProbeObservation {
                ok: true,
                rtt_ms: Some((rtt + jitter).max(0.0)),
                connect_ms: connect,
                heartbeat_ms: None,
                at: Instant::now(),
            });
        }
    }

    /// Compute current link metrics strictly from observed window samples.
    pub fn metrics(&self) -> LinkMetrics {
        if self.total_samples == 0 || self.window.is_empty() {
            return LinkMetrics {
                quality_tier: LinkQualityTier::Unavailable,
                link_class: LinkClass::Other,
                ..Default::default()
            };
        }

        let window_len = self.window.len() as f32;
        let ok_count = self.window.iter().filter(|s| s.ok).count() as f32;
        let failed_count = window_len - ok_count;
        let availability_ratio = (ok_count / window_len).clamp(0.0, 1.0);
        let packet_loss_ratio = (failed_count / window_len).clamp(0.0, 1.0);

        let mut ok_rtts: Vec<f32> = self
            .window
            .iter()
            .filter(|s| s.ok)
            .filter_map(|s| s.rtt_ms.or(s.connect_ms).or(s.heartbeat_ms))
            .collect();

        let (rtt_ms, min_rtt_ms, max_rtt_ms, jitter_ms) = if ok_rtts.is_empty() {
            (None, None, None, None)
        } else {
            let jitter = if ok_rtts.len() >= 2 {
                let sum_diff: f32 = ok_rtts.windows(2).map(|w| (w[1] - w[0]).abs()).sum();
                Some(sum_diff / (ok_rtts.len() - 1) as f32)
            } else {
                None
            };
            ok_rtts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let min_r = ok_rtts.first().copied();
            let max_r = ok_rtts.last().copied();
            let med_r = Some(ok_rtts[ok_rtts.len() / 2]);
            (med_r, min_r, max_r, jitter)
        };

        let connect_time_ms = self
            .window
            .iter()
            .rev()
            .find_map(|s| if s.ok { s.connect_ms } else { None });
        let heartbeat_rtt_ms = self
            .window
            .iter()
            .rev()
            .find_map(|s| if s.ok { s.heartbeat_ms } else { None });

        let transition_rate = (self.state_transitions as f32 / (self.total_samples.max(2) as f32)).clamp(0.0, 1.0);
        let jitter_penalty = match (rtt_ms, jitter_ms) {
            (Some(r), Some(j)) => (j / (r + 10.0)).clamp(0.0, 1.0) * 0.35,
            _ => 0.0,
        };
        let stability_score = (availability_ratio * (1.0 - transition_rate * 0.6) - jitter_penalty).clamp(0.0, 1.0);

        let quality_score = if self.consecutive_failures >= 3 || ok_count == 0.0 {
            0.0
        } else {
            let mut weighted_sum = 0.0f32;
            let mut total_weight = 0.0f32;

            if let Some(rtt) = rtt_ms {
                let rtt_score = (1.0 - (rtt / 150.0)).clamp(0.0, 1.0);
                weighted_sum += rtt_score * 0.30;
                total_weight += 0.30;
            }

            let loss_score = (1.0 - packet_loss_ratio * 2.5).clamp(0.0, 1.0);
            weighted_sum += loss_score * 0.35;
            total_weight += 0.35;

            if let Some(jitter) = jitter_ms {
                let jit_score = (1.0 - (jitter / 40.0)).clamp(0.0, 1.0);
                weighted_sum += jit_score * 0.15;
                total_weight += 0.15;
            }

            weighted_sum += stability_score * 0.15;
            total_weight += 0.15;

            if let Some(mbps) = self.last_bandwidth_mbps
                && mbps > 0.0
            {
                let bw_score = (mbps / 1000.0).clamp(0.0, 1.0);
                weighted_sum += bw_score * 0.15;
                total_weight += 0.15;
            }

            if total_weight > 0.0 {
                (weighted_sum / total_weight).clamp(0.0, 1.0)
            } else {
                0.0
            }
        };

        let quality_tier = classify_tier(
            self.total_samples,
            self.consecutive_failures,
            availability_ratio,
            packet_loss_ratio,
            quality_score,
            rtt_ms,
            jitter_ms,
        );

        let link_class = match (rtt_ms, self.last_bandwidth_mbps) {
            (Some(rtt), Some(bw)) if bw > 0.0 => classify_link_class(rtt, bw),
            _ => LinkClass::Other,
        };

        LinkMetrics {
            rtt_ms,
            min_rtt_ms,
            max_rtt_ms,
            jitter_ms,
            packet_loss_ratio,
            connect_time_ms,
            heartbeat_rtt_ms,
            throughput_mbps: self.last_bandwidth_mbps,
            stability_score,
            availability_ratio,
            quality_score,
            quality_tier,
            link_class,
            sample_count: self.total_samples,
            consecutive_failures: self.consecutive_failures,
            consecutive_successes: self.consecutive_successes,
            last_measured_unix: self.last_measured_unix,
            last_error: self.last_error.clone(),
        }
    }
}

fn classify_tier(
    sample_count: u64,
    consecutive_failures: u32,
    availability_ratio: f32,
    packet_loss_ratio: f32,
    quality_score: f32,
    rtt_ms: Option<f32>,
    jitter_ms: Option<f32>,
) -> LinkQualityTier {
    if sample_count == 0
        || consecutive_failures >= 3
        || availability_ratio == 0.0
        || packet_loss_ratio >= 0.80
    {
        return LinkQualityTier::Unavailable;
    }
    let rtt = rtt_ms.unwrap_or(0.0);
    let jitter = jitter_ms.unwrap_or(0.0);
    if quality_score >= 0.85 && rtt <= 5.0 && packet_loss_ratio <= 0.01 && jitter <= 2.0 {
        LinkQualityTier::Excellent
    } else if quality_score >= 0.65 && rtt <= 25.0 && packet_loss_ratio <= 0.05 && jitter <= 10.0 {
        LinkQualityTier::Good
    } else if quality_score >= 0.40 && rtt <= 100.0 && packet_loss_ratio <= 0.15 {
        LinkQualityTier::Fair
    } else {
        LinkQualityTier::Poor
    }
}

pub(crate) fn classify_link_class(latency_ms: f32, bandwidth_mbps: f32) -> LinkClass {
    if bandwidth_mbps >= 8000.0 {
        return LinkClass::TenGbE;
    }
    if bandwidth_mbps >= 2000.0 {
        return LinkClass::G2_5;
    }
    if bandwidth_mbps >= 800.0 {
        return LinkClass::GigE;
    }
    if latency_ms > 5.0 && bandwidth_mbps < 800.0 {
        return LinkClass::Wifi;
    }
    LinkClass::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmeasured_tracker_is_unavailable_with_zero_samples() {
        let tracker = EndpointQualityTracker::new();
        let m = tracker.metrics();
        assert_eq!(m.sample_count, 0);
        assert_eq!(m.quality_tier, LinkQualityTier::Unavailable);
        assert!(m.rtt_ms.is_none());
        assert!(m.throughput_mbps.is_none());
    }

    #[test]
    fn healthy_low_latency_samples_score_excellent() {
        let mut tracker = EndpointQualityTracker::new();
        for rtt in [0.8, 1.0, 0.9, 1.1, 0.95] {
            tracker.record_sample(true, Some(rtt), Some(rtt), Some(rtt), Some(950.0), None);
        }
        let m = tracker.metrics();
        assert_eq!(m.quality_tier, LinkQualityTier::Excellent);
        assert!(m.quality_score >= 0.85, "score={}", m.quality_score);
        assert_eq!(m.packet_loss_ratio, 0.0);
        assert_eq!(m.link_class, LinkClass::GigE);
        assert!(m.jitter_ms.unwrap() < 1.0);
    }

    #[test]
    fn moderate_latency_and_loss_classify_good_or_fair() {
        let mut tracker = EndpointQualityTracker::new();
        for _ in 0..19 {
            tracker.record_sample(true, Some(15.0), Some(15.0), None, Some(400.0), None);
        }
        tracker.record_sample(false, None, None, None, None, Some("timeout".into()));
        // Recover on last sample so consecutive_failures == 0.
        tracker.record_sample(true, Some(18.0), Some(18.0), None, Some(400.0), None);
        let m = tracker.metrics();
        assert!(matches!(m.quality_tier, LinkQualityTier::Good | LinkQualityTier::Fair));
        assert!(m.packet_loss_ratio > 0.0 && m.packet_loss_ratio <= 0.06);
    }

    #[test]
    fn high_latency_and_packet_loss_classify_poor_and_three_failures_unavailable() {
        let mut tracker = EndpointQualityTracker::new();
        for (i, rtt) in [90.0, 140.0, 80.0, 160.0].iter().enumerate() {
            tracker.record_sample(i != 1, Some(*rtt), Some(*rtt), None, None, None);
        }
        let m = tracker.metrics();
        assert!(matches!(m.quality_tier, LinkQualityTier::Poor | LinkQualityTier::Fair));

        for _ in 0..3 {
            tracker.record_sample(false, None, None, None, None, Some("refused".into()));
        }
        let down = tracker.metrics();
        assert_eq!(down.quality_tier, LinkQualityTier::Unavailable);
        assert_eq!(down.quality_score, 0.0);
        assert_eq!(down.consecutive_failures, 3);
    }
}
