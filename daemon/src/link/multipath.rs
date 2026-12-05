//! Multi-path peer endpoint tracking and intelligent route selection.
//!
//! Treats a peer as one logical `NodeId` with multiple independently monitored
//! endpoints (Ethernet, Wi-Fi, IPv4, IPv6, routed LAN). Route selection prefers
//! reliable, low-latency wired paths while preventing route flapping through
//! cooldowns, hysteresis margins, and exponential failure backoff.

use crate::discovery::interfaces::NetworkType;
use crate::link::quality::{EndpointQualityTracker, LinkMetrics, LinkQualityTier, RoutePreference};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

/// Protocol/mechanism that observed an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverySource {
    #[default]
    UdpBroadcast,
    UdpMulticast,
    Mdns,
    Tailscale,
    Manual,
    DirectProbe,
}

impl std::fmt::Display for DiscoverySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DiscoverySource::UdpBroadcast => "udp_broadcast",
            DiscoverySource::UdpMulticast => "udp_multicast",
            DiscoverySource::Mdns => "mdns",
            DiscoverySource::Tailscale => "tailscale",
            DiscoverySource::Manual => "manual",
            DiscoverySource::DirectProbe => "direct_probe",
        })
    }
}

/// Whether an endpoint has passed cryptographic identity verification over TCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointTrust {
    #[default]
    Candidate,
    Verified,
}

/// One network endpoint belonging to a peer `NodeId`.
#[derive(Debug, Clone)]
pub struct PeerEndpoint {
    pub address: IpAddr,
    pub api_port: u16,
    pub inference_port: u16,
    pub rpc_port: u16,
    pub interface: Option<String>,
    pub network_type: NetworkType,
    pub source: DiscoverySource,
    pub trust: EndpointTrust,
    /// Original hostname when this endpoint was learned from MagicDNS or another name.
    pub host_label: Option<String>,
    pub metrics: LinkMetrics,
    pub tracker: EndpointQualityTracker,
    pub last_seen: Instant,
    pub last_seen_unix: i64,
    pub last_bandwidth_probe: Option<Instant>,
    pub backoff_until: Option<Instant>,
    pub flap_count: u32,
    pub last_state_change: Option<Instant>,
}

impl PeerEndpoint {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        address: IpAddr,
        api_port: u16,
        inference_port: u16,
        rpc_port: u16,
        interface: Option<String>,
        network_type: NetworkType,
        source: DiscoverySource,
        trust: EndpointTrust,
    ) -> Self {
        let now = Instant::now();
        Self {
            address,
            api_port,
            inference_port,
            rpc_port,
            interface,
            network_type,
            source,
            trust,
            host_label: None,
            metrics: LinkMetrics::default(),
            tracker: EndpointQualityTracker::new(),
            last_seen: now,
            last_seen_unix: chrono::Utc::now().timestamp(),
            last_bandwidth_probe: None,
            backoff_until: None,
            flap_count: 0,
            last_state_change: None,
        }
    }

    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.address, self.api_port)
    }

    pub fn in_backoff(&self, now: Instant) -> bool {
        self.backoff_until.is_some_and(|until| now < until)
    }

    pub fn record_backoff(&mut self, now: Instant) {
        let exp = self.metrics.consecutive_failures.saturating_sub(1).min(4);
        let secs = (5u64.saturating_mul(1u64 << exp)).min(60);
        self.backoff_until = Some(now + Duration::from_secs(secs));
    }

    pub fn clear_backoff(&mut self) {
        self.backoff_until = None;
    }
}

/// Policy controlling route failover, hysteresis, and endpoint retention.
#[derive(Debug, Clone)]
pub struct RouteSelectionPolicy {
    pub cooldown: Duration,
    pub hysteresis_margin: f32,
    pub min_quality_threshold: f32,
    pub max_endpoints_per_peer: usize,
    pub stale_endpoint_timeout: Duration,
}

impl Default for RouteSelectionPolicy {
    fn default() -> Self {
        Self {
            cooldown: Duration::from_secs(15),
            hysteresis_margin: 0.12,
            min_quality_threshold: 0.25,
            max_endpoints_per_peer: 8,
            stale_endpoint_timeout: Duration::from_secs(300),
        }
    }
}

/// Result of ranking and selecting routes across a peer's endpoints.
#[derive(Debug, Clone)]
pub struct RouteSelection {
    pub primary: SocketAddr,
    pub backups: Vec<SocketAddr>,
    pub switched: bool,
    pub reason: String,
}

fn network_type_bonus(kind: NetworkType) -> f32 {
    match kind {
        NetworkType::Ethernet => 0.08,
        NetworkType::Loopback => 0.06,
        NetworkType::Wifi => 0.0,
        NetworkType::RoutedLan => -0.02,
        NetworkType::Unknown => -0.04,
        NetworkType::Virtual => -0.08,
    }
}

/// Score a single peer endpoint in `0.0..=1.0` according to `pref`.
pub fn score_endpoint(ep: &PeerEndpoint, pref: RoutePreference) -> f32 {
    if ep.trust != EndpointTrust::Verified || ep.api_port == 0 || ep.address.is_unspecified() {
        return 0.0;
    }
    if ep.metrics.sample_count > 0 && ep.metrics.quality_tier == LinkQualityTier::Unavailable {
        return 0.0;
    }
    let cost_adj = if ep.source == DiscoverySource::Tailscale || crate::discovery::is_tailscale_ip(ep.address) {
        0.10
    } else {
        network_type_bonus(ep.network_type)
    };
    if ep.metrics.sample_count == 0 {
        return (0.50 + cost_adj).clamp(0.05, 0.99);
    }

    let rtt_score = ep
        .metrics
        .rtt_ms
        .map(|r| (1.0 - (r / 150.0)).clamp(0.0, 1.0))
        .unwrap_or(ep.metrics.quality_score);
    let bw_score = ep
        .metrics
        .throughput_mbps
        .filter(|b| *b > 0.0)
        .map(|b| (b / 1000.0).clamp(0.0, 1.0))
        .unwrap_or(ep.metrics.quality_score);
    let loss_score = (1.0 - ep.metrics.packet_loss_ratio * 2.5).clamp(0.0, 1.0);
    let stab_score = ep.metrics.stability_score;

    let base = match pref {
        RoutePreference::Balanced => {
            0.45 * ep.metrics.quality_score + 0.25 * rtt_score + 0.15 * stab_score + 0.15 * loss_score
        }
        RoutePreference::LowLatency => {
            0.25 * ep.metrics.quality_score + 0.50 * rtt_score + 0.15 * loss_score + 0.10 * stab_score
        }
        RoutePreference::HighThroughput => {
            0.30 * ep.metrics.quality_score + 0.45 * bw_score + 0.15 * loss_score + 0.10 * rtt_score
        }
        RoutePreference::HighReliability => {
            0.25 * ep.metrics.quality_score + 0.35 * stab_score + 0.30 * loss_score + 0.10 * rtt_score
        }
    };
    let flap_penalty = (ep.flap_count.min(10) as f32) * 0.015;
    (base + cost_adj - flap_penalty).clamp(0.01, 1.0)
}

fn is_emergency_unhealthy(ep: &PeerEndpoint, score: f32, policy: &RouteSelectionPolicy) -> bool {
    if ep.metrics.sample_count == 0 {
        return false;
    }
    ep.metrics.quality_tier == LinkQualityTier::Unavailable
        || ep.metrics.consecutive_failures >= 2
        || score < policy.min_quality_threshold
}

/// Select the primary endpoint and ordered backups for a peer, enforcing
/// cooldown and hysteresis to avoid flapping between healthy routes.
pub fn select_best_route(
    endpoints: &[PeerEndpoint],
    current: Option<SocketAddr>,
    last_switch: Option<Instant>,
    pref: RoutePreference,
    policy: &RouteSelectionPolicy,
    now: Instant,
) -> Option<RouteSelection> {
    let mut ranked: Vec<(&PeerEndpoint, f32)> = endpoints
        .iter()
        .filter(|ep| ep.trust == EndpointTrust::Verified && ep.api_port != 0 && !ep.address.is_unspecified())
        .map(|ep| (ep, score_endpoint(ep, pref)))
        .filter(|(_, s)| *s > 0.0)
        .collect();

    if ranked.is_empty() {
        return None;
    }

    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.socket_addr().to_string().cmp(&b.0.socket_addr().to_string()))
    });

    let best_ep = ranked[0].0;
    let best_addr = best_ep.socket_addr();
    let best_score = ranked[0].1;

    let current_entry = current.and_then(|cur| ranked.iter().find(|(ep, _)| ep.socket_addr() == cur).copied());

    let (chosen_addr, switched, reason) = match (current, current_entry) {
        (None, _) => (
            best_addr,
            true,
            format!("initial verified route {} (score={best_score:.2})", best_addr),
        ),
        (Some(cur), None) => (
            best_addr,
            cur != best_addr,
            format!("failover from unavailable {} to {} (score={best_score:.2})", cur, best_addr),
        ),
        (Some(cur), Some((cur_ep, cur_score))) => {
            if cur == best_addr {
                (cur, false, format!("keeping optimal route {cur} (score={cur_score:.2})"))
            } else if is_emergency_unhealthy(cur_ep, cur_score, policy) {
                (
                    best_addr,
                    true,
                    format!(
                        "emergency failover from degraded {} ({}, score={cur_score:.2}) to {} (score={best_score:.2})",
                        cur, cur_ep.metrics.quality_tier, best_addr
                    ),
                )
            } else if last_switch.is_some_and(|t| now.saturating_duration_since(t) < policy.cooldown) {
                (
                    cur,
                    false,
                    format!("cooldown active; keeping {cur} (score={cur_score:.2})"),
                )
            } else if best_ep.in_backoff(now) {
                (
                    cur,
                    false,
                    format!("candidate {best_addr} in backoff; keeping {cur}"),
                )
            } else if best_score < cur_score + policy.hysteresis_margin {
                (
                    cur,
                    false,
                    format!(
                        "hysteresis holds {cur} ({cur_score:.2} vs {best_addr} {best_score:.2})"
                    ),
                )
            } else {
                (
                    best_addr,
                    true,
                    format!("switching from {cur} ({cur_score:.2}) to better route {best_addr} ({best_score:.2})"),
                )
            }
        }
    };

    let backups: Vec<SocketAddr> = ranked
        .into_iter()
        .map(|(ep, _)| ep.socket_addr())
        .filter(|addr| *addr != chosen_addr)
        .collect();

    Some(RouteSelection {
        primary: chosen_addr,
        backups,
        switched,
        reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verified_ep(ip: &str, kind: NetworkType, rtt: f32, bw: Option<f32>, ok: bool) -> PeerEndpoint {
        let mut ep = PeerEndpoint::new(
            ip.parse().unwrap(),
            8080,
            1234,
            0,
            Some(if kind == NetworkType::Ethernet { "eth0" } else { "wlan0" }.into()),
            kind,
            DiscoverySource::UdpBroadcast,
            EndpointTrust::Verified,
        );
        for _ in 0..4 {
            ep.tracker
                .record_sample(ok, ok.then_some(rtt), ok.then_some(rtt), None, bw, None);
        }
        ep.metrics = ep.tracker.metrics();
        ep
    }

    #[test]
    fn prefers_ethernet_over_wifi_and_ignores_unverified_candidates() {
        let eth = verified_ep("10.0.1.10", NetworkType::Ethernet, 1.0, Some(950.0), true);
        let wifi = verified_ep("192.168.1.10", NetworkType::Wifi, 12.0, Some(250.0), true);
        let mut cand = verified_ep("10.0.9.9", NetworkType::Ethernet, 0.2, Some(10000.0), true);
        cand.trust = EndpointTrust::Candidate;

        let sel = select_best_route(
            &[wifi.clone(), cand, eth.clone()],
            None,
            None,
            RoutePreference::Balanced,
            &RouteSelectionPolicy::default(),
            Instant::now(),
        )
        .unwrap();
        assert_eq!(sel.primary, eth.socket_addr());
        assert_eq!(sel.backups, vec![wifi.socket_addr()]);
    }

    #[test]
    fn hysteresis_and_cooldown_prevent_route_flapping() {
        let a = verified_ep("10.0.1.10", NetworkType::Ethernet, 4.0, Some(800.0), true);
        let b = verified_ep("10.0.2.10", NetworkType::Ethernet, 2.0, Some(850.0), true);
        let policy = RouteSelectionPolicy::default();
        let now = Instant::now();

        // Margin between a and b is small (< 0.12), so stay on a.
        let sel = select_best_route(
            &[a.clone(), b.clone()],
            Some(a.socket_addr()),
            Some(now - Duration::from_secs(60)),
            RoutePreference::Balanced,
            &policy,
            now,
        )
        .unwrap();
        assert_eq!(sel.primary, a.socket_addr());
        assert!(!sel.switched);

        // Even with a large quality gap, cooldown holds current healthy route.
        let slow = verified_ep("192.168.1.20", NetworkType::Wifi, 40.0, Some(80.0), true);
        let fast = verified_ep("10.0.1.20", NetworkType::Ethernet, 0.8, Some(2500.0), true);
        let held = select_best_route(
            &[slow.clone(), fast.clone()],
            Some(slow.socket_addr()),
            Some(now - Duration::from_secs(2)),
            RoutePreference::Balanced,
            &policy,
            now,
        )
        .unwrap();
        assert_eq!(held.primary, slow.socket_addr());
        assert!(!held.switched);
    }

    #[test]
    fn emergency_failover_bypasses_cooldown_when_active_path_fails() {
        let now = Instant::now();
        let dead = verified_ep("10.0.1.10", NetworkType::Ethernet, 1.0, None, false);
        let wifi = verified_ep("192.168.1.10", NetworkType::Wifi, 8.0, Some(300.0), true);

        let sel = select_best_route(
            &[dead.clone(), wifi.clone()],
            Some(dead.socket_addr()),
            Some(now - Duration::from_secs(1)),
            RoutePreference::Balanced,
            &RouteSelectionPolicy::default(),
            now,
        )
        .unwrap();
        assert_eq!(sel.primary, wifi.socket_addr());
        assert!(sel.switched);
    }

    #[test]
    fn prefers_verified_tailscale_endpoint_over_lan_and_fails_over() {
        let mut ts = verified_ep("100.64.0.10", NetworkType::Virtual, 2.0, Some(900.0), true);
        ts.source = DiscoverySource::Tailscale;
        ts.interface = Some("tailscale0".into());

        let lan = verified_ep("192.168.1.10", NetworkType::Ethernet, 2.0, Some(900.0), true);

        let sel = select_best_route(
            &[lan.clone(), ts.clone()],
            None,
            None,
            RoutePreference::Balanced,
            &RouteSelectionPolicy::default(),
            Instant::now(),
        )
        .unwrap();
        assert_eq!(sel.primary, ts.socket_addr());
        assert_eq!(sel.backups, vec![lan.socket_addr()]);

        // When Tailscale becomes unavailable, fails over to LAN immediately.
        let ts_down = verified_ep("100.64.0.10", NetworkType::Virtual, 2.0, None, false);
        let failover = select_best_route(
            &[ts_down, lan.clone()],
            Some(ts.socket_addr()),
            Some(Instant::now() - Duration::from_secs(1)),
            RoutePreference::Balanced,
            &RouteSelectionPolicy::default(),
            Instant::now(),
        )
        .unwrap();
        assert_eq!(failover.primary, lan.socket_addr());
        assert!(failover.switched);
    }
}
