//! Tailscale peer auto-discovery via `tailscale status --json`.
//!
//! Periodically shells out to `tailscale status --json` (with a 5s timeout),
//! filters out `Self` and offline peers, probes online `100.64.0.0/10` peers
//! over HTTP `/api/node/identity` with bounded concurrency, and registers
//! verified `lm-swarm` peers through the existing discovery/trust pipeline.
//! If `tailscale` is not installed or is stopped, logs once and backs off
//! cleanly without panicking or spamming logs.

use crate::control::{ConnectionState, SwarmControl};
use crate::discovery::beacon::{
    peer_from_verified_beacon, Beacon, DiscoveryDiagnostics, DiscoveryEvent, DiscoveryState,
    PeerInfo,
};
use crate::discovery::interfaces::{
    classify_remote_ip, enumerate_interfaces, format_http_origin, is_tailscale_cgnat,
    LocalInterface, NetworkType, SubnetFilter,
};
use crate::identity::NodeId;
use crate::link::{DiscoverySource, EndpointTrust};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{debug, info};

/// Timeout for `tailscale status --json` subprocess execution.
const STATUS_CMD_TIMEOUT: Duration = Duration::from_secs(5);
/// TCP connect timeout when probing candidate Tailscale peers.
const PROBE_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const PROBE_TCP_KEEPALIVE: Duration = Duration::from_secs(15);
/// Total HTTP request timeout when fetching `/api/node/identity`.
const PROBE_TOTAL_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum concurrent HTTP identity probes per poll cycle.
const MAX_CONCURRENT_PROBES: usize = 8;
/// Maximum backoff when Tailscale is missing, stopped, or failing.
const MAX_BACKOFF_SECS: u64 = 300;

#[derive(Debug, Clone, PartialEq)]
pub struct TailscaleCandidate {
    pub ip: Ipv4Addr,
    pub dns_name: Option<String>,
    pub host_name: Option<String>,
    pub connection_path: String,
    pub rtt_ms: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct TailscaleDiscoveryConfig {
    pub poll_interval: Duration,
    pub peer_port: u16,
}

#[derive(Debug, Deserialize)]
struct TailscaleStatusRaw {
    #[serde(rename = "BackendState", default)]
    backend_state: Option<String>,
    #[serde(rename = "Self", default)]
    self_node: Option<TailscalePeerRaw>,
    #[serde(rename = "Peer", default)]
    peer: Option<HashMap<String, TailscalePeerRaw>>,
}

#[derive(Debug, Deserialize)]
struct TailscalePeerRaw {
    #[serde(rename = "ID", default)]
    id: Option<String>,
    #[serde(rename = "PublicKey", default)]
    public_key: Option<String>,
    #[serde(rename = "HostName", default)]
    host_name: Option<String>,
    #[serde(rename = "DNSName", default)]
    dns_name: Option<String>,
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Option<Vec<String>>,
    #[serde(rename = "Online", default)]
    online: bool,
    #[serde(rename = "CurAddr", default)]
    cur_addr: Option<String>,
    #[serde(rename = "Relay", default)]
    relay: Option<String>,
    #[serde(rename = "Latency", default)]
    latency_ms: Option<f64>,
}

#[derive(Debug)]
enum PollError {
    MissingBinary,
    TimedOut,
    CommandFailed(String),
    ParseFailed(String),
}

impl std::fmt::Display for PollError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PollError::MissingBinary => f.write_str("tailscale CLI not found on PATH"),
            PollError::TimedOut => f.write_str("tailscale status --json timed out"),
            PollError::CommandFailed(msg) => write!(f, "tailscale status --json failed: {msg}"),
            PollError::ParseFailed(msg) => write!(f, "tailscale status --json parse error: {msg}"),
        }
    }
}

fn non_empty_trimmed(opt: Option<&str>, strip_trailing_dot: bool) -> Option<String> {
    let raw = opt?.trim();
    let cleaned = if strip_trailing_dot {
        raw.trim_end_matches('.')
    } else {
        raw
    };
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

fn collect_ipv4_tailscale_ips(ips: Option<&[String]>) -> Vec<Ipv4Addr> {
    let Some(ips) = ips else {
        return Vec::new();
    };
    ips.iter()
        .filter_map(|s| s.trim().parse::<Ipv4Addr>().ok())
        .filter(|ip| is_tailscale_cgnat(*ip))
        .collect()
}

fn derive_connection_path(peer: &TailscalePeerRaw) -> String {
    if peer
        .cur_addr
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        "direct".to_string()
    } else if peer
        .relay
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        "relay".to_string()
    } else {
        "unknown".to_string()
    }
}

/// Parse `tailscale status --json` output into deduplicated online IPv4 peer candidates.
pub fn parse_tailscale_status(raw_json: &str) -> anyhow::Result<Vec<TailscaleCandidate>> {
    let status: TailscaleStatusRaw = serde_json::from_str(raw_json)?;
    if let Some(ref state) = status.backend_state {
        let trimmed = state.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("Running") {
            anyhow::bail!("tailscale backend state is '{trimmed}'");
        }
    }

    let self_id = status
        .self_node
        .as_ref()
        .and_then(|s| non_empty_trimmed(s.id.as_deref(), false));
    let self_pubkey = status
        .self_node
        .as_ref()
        .and_then(|s| non_empty_trimmed(s.public_key.as_deref(), false));
    let self_ips: HashSet<Ipv4Addr> = status
        .self_node
        .as_ref()
        .map(|s| {
            collect_ipv4_tailscale_ips(s.tailscale_ips.as_deref())
                .into_iter()
                .collect()
        })
        .unwrap_or_default();

    let mut seen_ips: HashSet<Ipv4Addr> = HashSet::new();
    let mut candidates = Vec::new();

    for peer in status.peer.unwrap_or_default().into_values() {
        if !peer.online {
            continue;
        }
        let peer_id = non_empty_trimmed(peer.id.as_deref(), false);
        let peer_pubkey = non_empty_trimmed(peer.public_key.as_deref(), false);
        if self_id.is_some() && peer_id == self_id {
            continue;
        }
        if self_pubkey.is_some() && peer_pubkey == self_pubkey {
            continue;
        }

        let dns_name = non_empty_trimmed(peer.dns_name.as_deref(), true);
        let host_name = non_empty_trimmed(peer.host_name.as_deref(), false);
        let connection_path = derive_connection_path(&peer);
        let rtt_ms = peer
            .latency_ms
            .filter(|v| v.is_finite() && *v >= 0.0);

        for ip in collect_ipv4_tailscale_ips(peer.tailscale_ips.as_deref()) {
            if self_ips.contains(&ip) || !seen_ips.insert(ip) {
                continue;
            }
            candidates.push(TailscaleCandidate {
                ip,
                dns_name: dns_name.clone(),
                host_name: host_name.clone(),
                connection_path: connection_path.clone(),
                rtt_ms,
            });
        }
    }

    candidates.sort_by_key(|c| c.ip);
    Ok(candidates)
}

async fn poll_tailscale_status() -> Result<Vec<TailscaleCandidate>, PollError> {
    let cmd = tokio::process::Command::new("tailscale")
        .args(["status", "--json"])
        .kill_on_drop(true)
        .output();

    let output = match tokio::time::timeout(STATUS_CMD_TIMEOUT, cmd).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(PollError::MissingBinary);
        }
        Ok(Err(e)) => {
            return Err(PollError::CommandFailed(e.to_string()));
        }
        Err(_) => {
            return Err(PollError::TimedOut);
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exit status {}", output.status)
        };
        return Err(PollError::CommandFailed(detail));
    }

    let raw = String::from_utf8_lossy(&output.stdout);
    parse_tailscale_status(&raw).map_err(|e| PollError::ParseFailed(e.to_string()))
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TailscaleDiscoveryResult {
    pub available: bool,
    pub error: Option<String>,
    pub total_candidates: usize,
    pub discovered: Vec<String>,
}

/// Detect the local machine's Tailscale IPv4 address (`100.64.0.0/10`) via
/// local network interfaces without blocking on external subprocesses.
pub fn detect_local_tailscale_ip() -> Option<String> {
    let reachable = crate::discovery::interfaces::local_reachable_addresses();
    reachable.tailscale_ips.first().cloned()
}

/// Detect the local machine's Tailscale IPv6 address (`fd7a:115c:a1e0::/48`)
/// via local network interfaces without blocking on external subprocesses.
pub fn detect_local_tailscale_ipv6() -> Option<String> {
    enumerate_interfaces().into_iter().find_map(|iface| {
        if !iface.is_up || iface.is_loopback {
            return None;
        }
        match iface.addr {
            IpAddr::V6(v6) if (u128::from(v6) >> 80) == 0xfd7a_115c_a1e0 => Some(v6.to_string()),
            _ => None,
        }
    })
}

type TailscaleCacheEntry = (Instant, Vec<TailscaleCandidate>);
static TAILSCALE_STATUS_CACHE: OnceLock<Mutex<Option<TailscaleCacheEntry>>> = OnceLock::new();
const TAILSCALE_CACHE_FRESH_TTL: Duration = Duration::from_secs(10);
const TAILSCALE_CACHE_STALE_FALLBACK_TTL: Duration = Duration::from_secs(60);

async fn poll_tailscale_status_cached() -> Result<Vec<TailscaleCandidate>, PollError> {
    let cache = TAILSCALE_STATUS_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((ts, ref cached)) = *guard
        && ts.elapsed() < TAILSCALE_CACHE_FRESH_TTL
    {
        return Ok(cached.clone());
    }
    match poll_tailscale_status().await {
        Ok(candidates) => {
            if let Ok(mut guard) = cache.lock() {
                *guard = Some((Instant::now(), candidates.clone()));
            }
            Ok(candidates)
        }
        Err(err) => {
            if let Ok(guard) = cache.lock()
                && let Some((ts, ref cached)) = *guard
                && ts.elapsed() < TAILSCALE_CACHE_STALE_FALLBACK_TTL
            {
                return Ok(cached.clone());
            }
            Err(err)
        }
    }
}

/// Asynchronous Tailscale IPv4 detection: checks local interfaces first,
/// falling back to `tailscale ip -4` via `tokio::process::Command` with timeout.
pub async fn detect_local_tailscale_ip_async() -> Option<String> {
    if let Some(ip) = detect_local_tailscale_ip() {
        return Some(ip);
    }
    let output = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::process::Command::new("tailscale")
            .args(["ip", "-4"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .map(str::trim)
        .find(|line| line.parse::<Ipv4Addr>().is_ok_and(is_tailscale_cgnat))
        .map(str::to_string)
}

/// One-shot Tailscale peer discovery via `tailscale status --json` and probing
/// `http://<peer-ip>:<port>/api/node/identity` with a 2s timeout.
pub async fn discover_tailscale_peers_once(
    swarm: &Arc<SwarmControl>,
    port: u16,
) -> TailscaleDiscoveryResult {
    let candidates = match poll_tailscale_status_cached().await {
        Ok(c) => c,
        Err(err) => {
            return TailscaleDiscoveryResult {
                available: false,
                error: Some(err.to_string()),
                total_candidates: 0,
                discovered: Vec::new(),
            };
        }
    };
    for candidate in &candidates {
        swarm.update_tailscale_link_meta_by_ip(
            IpAddr::V4(candidate.ip),
            candidate.connection_path.clone(),
            candidate.rtt_ms,
        );
    }
    let total_candidates = candidates.len();
    let Ok(client) = reqwest::Client::builder()
        .connect_timeout(PROBE_CONNECT_TIMEOUT)
        .tcp_keepalive(PROBE_TCP_KEEPALIVE)
        .timeout(PROBE_TOTAL_TIMEOUT)
        .build()
    else {
        return TailscaleDiscoveryResult {
            available: false,
            error: Some("failed to build HTTP probe client".into()),
            total_candidates,
            discovered: Vec::new(),
        };
    };
    let local_ifaces = Arc::new(enumerate_interfaces());
    let self_id = swarm.identity();
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_PROBES));
    let mut join_set = JoinSet::new();
    for candidate in candidates {
        let ip = IpAddr::V4(candidate.ip);
        if !swarm.subnet_filter().allows_ip(ip) {
            continue;
        }
        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        let client = client.clone();
        let ifaces = Arc::clone(&local_ifaces);
        join_set.spawn(async move {
            let _permit = permit;
            let probed = probe_candidate_with_rtt(&client, &candidate, port, self_id, &ifaces).await;
            (candidate, probed)
        });
    }
    let mut discovered = Vec::new();
    while let Some(joined) = join_set.join_next().await {
        if let Ok((candidate, Some((peer, probe_rtt_ms)))) = joined {
            let peer_id = peer.node_id;
            let label = format!("{} ({})", peer.name, candidate.ip);
            let _ = swarm.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer));
            swarm.update_tailscale_link_meta(
                peer_id,
                candidate.connection_path,
                candidate.rtt_ms.or(Some(probe_rtt_ms)),
            );
            discovered.push(label);
        }
    }
    TailscaleDiscoveryResult {
        available: true,
        error: None,
        total_candidates,
        discovered,
    }
}

/// Probe a Tailscale peer's `/api/node/identity` endpoint and return verified
/// peer info together with the measured HTTP probe latency in milliseconds.
pub async fn probe_candidate_with_rtt(
    client: &reqwest::Client,
    candidate: &TailscaleCandidate,
    port: u16,
    self_id: NodeId,
    local_ifaces: &[LocalInterface],
) -> Option<(PeerInfo, f64)> {
    let ip = IpAddr::V4(candidate.ip);
    let url = format!("{}/api/node/identity", format_http_origin(ip, port));
    let started = Instant::now();
    let resp = client.get(&url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    let probe_rtt_ms = started.elapsed().as_secs_f64() * 1000.0;
    let beacon = Beacon::from_bytes(&bytes).ok()?;
    let mut peer = peer_from_verified_beacon(&beacon, ip)?;
    if peer.node_id == self_id {
        return None;
    }
    peer.api_port = port;
    peer.source = DiscoverySource::Tailscale;
    let (iface, net_type) = classify_remote_ip(ip, local_ifaces);
    if iface.is_none() {
        peer.interface = Some("tailscale0".into());
        peer.network_type = NetworkType::Virtual;
    } else {
        peer.interface = iface;
        peer.network_type = net_type;
    }
    Some((peer, probe_rtt_ms))
}

/// Probe a Tailscale peer's `/api/node/identity` endpoint and verify its signed beacon.
pub async fn probe_candidate(
    client: &reqwest::Client,
    candidate: &TailscaleCandidate,
    port: u16,
    self_id: NodeId,
    local_ifaces: &[LocalInterface],
) -> Option<PeerInfo> {
    probe_candidate_with_rtt(client, candidate, port, self_id, local_ifaces)
        .await
        .map(|(peer, _)| peer)
}

async fn sleep_or_shutdown(
    duration: Duration,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        biased;
        result = shutdown.changed() => {
            result.is_err() || *shutdown.borrow()
        }
        _ = tokio::time::sleep(duration) => {
            *shutdown.borrow()
        }
    }
}

/// Resilient supervisor polling `tailscale status --json` and probing online peers.
pub async fn run_tailscale_supervisor(
    cfg: TailscaleDiscoveryConfig,
    self_id: NodeId,
    swarm: Arc<SwarmControl>,
    subnet_filter: SubnetFilter,
    diagnostics: Arc<RwLock<DiscoveryDiagnostics>>,
    tx: tokio::sync::mpsc::UnboundedSender<DiscoveryEvent>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let Ok(client) = reqwest::Client::builder()
        .connect_timeout(PROBE_CONNECT_TIMEOUT)
        .tcp_keepalive(PROBE_TCP_KEEPALIVE)
        .timeout(PROBE_TOTAL_TIMEOUT)
        .build()
    else {
        if let Ok(mut d) = diagnostics.write() {
            d.tailscale_state = DiscoveryState::Stopped;
        }
        return;
    };

    let poll_interval = cfg.poll_interval.max(Duration::from_secs(1));
    let mut unavailable_logged = false;
    let mut consecutive_failures: u32 = 0;

    loop {
        if *shutdown.borrow() {
            break;
        }

        let poll_res = tokio::select! {
            biased;
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
            res = poll_tailscale_status() => res,
        };

        match poll_res {
            Ok(candidates) => {
                if unavailable_logged {
                    info!("tailscale status recovered; resuming Tailscale peer discovery");
                    unavailable_logged = false;
                }
                consecutive_failures = 0;
                if let Ok(mut d) = diagnostics.write() {
                    d.tailscale_state = DiscoveryState::Active;
                }

                for c in &candidates {
                    swarm.update_tailscale_link_meta_by_ip(
                        IpAddr::V4(c.ip),
                        c.connection_path.clone(),
                        c.rtt_ms,
                    );
                }

                let connected_endpoints: HashSet<(IpAddr, u16)> = swarm
                    .all_nodes()
                    .into_iter()
                    .filter(|n| n.connection_state == ConnectionState::Connected)
                    .flat_map(|n| {
                        let mut addrs: Vec<(IpAddr, u16)> = n
                            .endpoints
                            .into_iter()
                            .filter(|ep| ep.trust == EndpointTrust::Verified)
                            .map(|ep| (ep.address, ep.api_port))
                            .collect();
                        addrs.push((n.address, n.api_port));
                        addrs
                    })
                    .collect();

                let to_probe: Vec<TailscaleCandidate> = candidates
                    .into_iter()
                    .filter(|c| {
                        let ip = IpAddr::V4(c.ip);
                        subnet_filter.allows_ip(ip)
                            && !connected_endpoints.contains(&(ip, cfg.peer_port))
                    })
                    .collect();

                if !to_probe.is_empty() {
                    let local_ifaces = Arc::new(enumerate_interfaces());
                    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_PROBES));
                    let mut join_set = JoinSet::new();

                    for candidate in to_probe {
                        let permit = match sem.clone().acquire_owned().await {
                            Ok(p) => p,
                            Err(_) => break,
                        };
                        let client = client.clone();
                        let ifaces = Arc::clone(&local_ifaces);
                        let port = cfg.peer_port;
                        join_set.spawn(async move {
                            let _permit = permit;
                            let path = candidate.connection_path.clone();
                            let ts_rtt = candidate.rtt_ms;
                            probe_candidate_with_rtt(&client, &candidate, port, self_id, &ifaces)
                                .await
                                .map(|(peer, probe_rtt)| (peer, path, ts_rtt.or(Some(probe_rtt))))
                        });
                    }

                    loop {
                        tokio::select! {
                            biased;
                            result = shutdown.changed() => {
                                if result.is_err() || *shutdown.borrow() {
                                    join_set.abort_all();
                                    if let Ok(mut d) = diagnostics.write() {
                                        d.tailscale_state = DiscoveryState::Stopped;
                                    }
                                    return;
                                }
                            }
                            joined = join_set.join_next() => match joined {
                                Some(Ok(Some((peer, path, rtt_ms)))) => {
                                    swarm.update_tailscale_link_meta(peer.node_id, path, rtt_ms);
                                    let _ = tx.send(DiscoveryEvent::PeerDiscovered(peer));
                                }
                                Some(_) => {}
                                None => break,
                            }
                        }
                    }
                }

                if sleep_or_shutdown(poll_interval, &mut shutdown).await {
                    break;
                }
            }
            Err(err) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                let is_missing = matches!(err, PollError::MissingBinary);
                if let Ok(mut d) = diagnostics.write() {
                    d.tailscale_state = if is_missing {
                        DiscoveryState::Stopped
                    } else {
                        DiscoveryState::Degraded
                    };
                }
                if !unavailable_logged {
                    if is_missing {
                        info!(error = %err, "Tailscale discovery inactive; backing off");
                    } else {
                        debug!(error = %err, "Tailscale status unavailable; backing off");
                    }
                    unavailable_logged = true;
                }
                let backoff = if is_missing {
                    Duration::from_secs(MAX_BACKOFF_SECS)
                } else {
                    let mult = 1u64 << consecutive_failures.min(4);
                    Duration::from_secs(
                        poll_interval
                            .as_secs()
                            .saturating_mul(mult)
                            .min(MAX_BACKOFF_SECS),
                    )
                };
                if sleep_or_shutdown(backoff, &mut shutdown).await {
                    break;
                }
            }
        }
    }

    if let Ok(mut d) = diagnostics.write() {
        d.tailscale_state = DiscoveryState::Stopped;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::build_own_beacon;
    use crate::identity::NodeIdentity;

    #[test]
    fn parse_extracts_online_ipv4_peers_and_skips_self_and_offline() {
        let json = r#"{
            "BackendState": "Running",
            "Self": {
                "ID": "self-id",
                "PublicKey": "nodekey:self",
                "HostName": "livingroom-ms-7e51",
                "DNSName": "livingroom-ms-7e51.tail1234.ts.net.",
                "TailscaleIPs": ["100.64.0.10", "fd7a:115c:a1e0::1"],
                "Online": true
            },
            "Peer": {
                "nodekey:p1": {
                    "ID": "peer-1",
                    "PublicKey": "nodekey:p1",
                    "HostName": "gamingpc",
                    "DNSName": "gamingpc.tail1234.ts.net.",
                    "TailscaleIPs": ["100.64.0.20", "fd7a:115c:a1e0::2"],
                    "Online": true
                },
                "nodekey:p2": {
                    "ID": "peer-2",
                    "PublicKey": "nodekey:p2",
                    "HostName": "laptop",
                    "DNSName": "laptop.tail1234.ts.net.",
                    "TailscaleIPs": ["100.100.5.6"],
                    "Online": false
                },
                "nodekey:self": {
                    "ID": "self-id",
                    "PublicKey": "nodekey:self",
                    "HostName": "livingroom-ms-7e51",
                    "DNSName": "livingroom-ms-7e51.tail1234.ts.net.",
                    "TailscaleIPs": ["100.64.0.10"],
                    "Online": true
                },
                "nodekey:v6only": {
                    "ID": "peer-3",
                    "PublicKey": "nodekey:p3",
                    "HostName": "v6box",
                    "DNSName": "v6box.tail1234.ts.net.",
                    "TailscaleIPs": ["fd7a:115c:a1e0::3"],
                    "Online": true
                },
                "nodekey:dup-self-ip": {
                    "ID": "peer-4",
                    "PublicKey": "nodekey:p4",
                    "HostName": "clone",
                    "DNSName": "",
                    "TailscaleIPs": ["100.64.0.10", "100.64.0.30"],
                    "Online": true
                }
            }
        }"#;

        let parsed = parse_tailscale_status(json).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].ip, Ipv4Addr::new(100, 64, 0, 20));
        assert_eq!(
            parsed[0].dns_name.as_deref(),
            Some("gamingpc.tail1234.ts.net")
        );
        assert_eq!(parsed[0].host_name.as_deref(), Some("gamingpc"));

        assert_eq!(parsed[1].ip, Ipv4Addr::new(100, 64, 0, 30));
        assert_eq!(parsed[1].dns_name, None);
        assert_eq!(parsed[1].host_name.as_deref(), Some("clone"));
    }

    #[test]
    fn parse_handles_null_or_empty_peers() {
        let json = r#"{"BackendState":"Running","Peer":null}"#;
        let parsed = parse_tailscale_status(json).unwrap();
        assert!(parsed.is_empty());

        let json2 = r#"{"BackendState":"Running"}"#;
        assert!(parse_tailscale_status(json2).unwrap().is_empty());
    }

    #[test]
    fn parse_rejects_stopped_backend_and_invalid_json() {
        let stopped = r#"{"BackendState":"Stopped","Peer":{}}"#;
        assert!(parse_tailscale_status(stopped).is_err());
        assert!(parse_tailscale_status("not json{").is_err());
    }

    #[tokio::test]
    async fn probe_candidate_verifies_signed_beacon_and_skips_self() {
        let peer_ident = NodeIdentity::generate("ts-peer".into()).unwrap();
        let self_ident = NodeIdentity::generate("ts-self".into()).unwrap();
        let beacon = build_own_beacon(
            peer_ident.id(),
            peer_ident.public_key_hex(),
            "ts-peer".into(),
            8080,
            vec!["qwen2.5".into()],
            None,
            None,
            None,
            0,
            1234,
            &peer_ident.signing_key().unwrap(),
        )
        .unwrap();

        let body_ok = Arc::new(RwLock::new(beacon.to_bytes().unwrap()));
        let body_ref = Arc::clone(&body_ok);
        let app = axum::Router::new().route(
            "/api/node/identity",
            axum::routing::get(move || {
                let bytes = body_ref.read().unwrap().clone();
                async move { bytes }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::builder()
            .connect_timeout(PROBE_CONNECT_TIMEOUT)
        .tcp_keepalive(PROBE_TCP_KEEPALIVE)
            .timeout(PROBE_TOTAL_TIMEOUT)
            .build()
            .unwrap();

        let cand = TailscaleCandidate {
            ip: Ipv4Addr::LOCALHOST,
            dns_name: Some("ts-peer.tail1234.ts.net".into()),
            host_name: Some("ts-peer".into()),
            connection_path: "direct".into(),
            rtt_ms: None,
        };

        let (verified, measured_rtt) = probe_candidate_with_rtt(&client, &cand, port, self_ident.id(), &[])
            .await
            .unwrap();
        assert!(measured_rtt.is_finite() && measured_rtt >= 0.0);
        assert_eq!(verified.node_id, peer_ident.id());
        assert_eq!(verified.api_port, port);
        assert_eq!(verified.source, DiscoverySource::Tailscale);
        assert_eq!(verified.interface.as_deref(), Some("lo"));
        assert_eq!(verified.network_type, NetworkType::Loopback);

        // Self node ID must be ignored.
        assert!(
            probe_candidate(&client, &cand, port, peer_ident.id(), &[])
                .await
                .is_none()
        );

        // Tampered signature must be rejected.
        let mut bad = beacon.clone();
        bad.sig = "00".repeat(64);
        *body_ok.write().unwrap() = bad.to_bytes().unwrap();
        assert!(
            probe_candidate(&client, &cand, port, self_ident.id(), &[])
                .await
                .is_none()
        );
    }

    #[test]
    fn parse_derives_direct_relay_unknown_and_rtt() {
        let json = r#"{
            "BackendState": "Running",
            "Peer": {
                "nodekey:direct": {
                    "ID": "p1",
                    "PublicKey": "nodekey:direct",
                    "HostName": "direct-rig",
                    "TailscaleIPs": ["100.64.0.11"],
                    "CurAddr": "192.168.1.50:41641",
                    "Relay": "dfw",
                    "Latency": 3.5,
                    "Online": true
                },
                "nodekey:relay": {
                    "ID": "p2",
                    "PublicKey": "nodekey:relay",
                    "HostName": "relay-rig",
                    "TailscaleIPs": ["100.64.0.12"],
                    "CurAddr": "",
                    "Relay": "ord",
                    "Online": true
                },
                "nodekey:unknown": {
                    "ID": "p3",
                    "PublicKey": "nodekey:unknown",
                    "HostName": "unknown-rig",
                    "TailscaleIPs": ["100.64.0.13"],
                    "Online": true
                }
            }
        }"#;

        let parsed = parse_tailscale_status(json).unwrap();
        assert_eq!(parsed.len(), 3);
        let direct = parsed.iter().find(|c| c.host_name.as_deref() == Some("direct-rig")).unwrap();
        let relay = parsed.iter().find(|c| c.host_name.as_deref() == Some("relay-rig")).unwrap();
        let unknown = parsed.iter().find(|c| c.host_name.as_deref() == Some("unknown-rig")).unwrap();
        assert_eq!(direct.connection_path, "direct");
        assert_eq!(direct.rtt_ms, Some(3.5));
        assert_eq!(relay.connection_path, "relay");
        assert_eq!(relay.rtt_ms, None);
        assert_eq!(unknown.connection_path, "unknown");
        assert_eq!(unknown.rtt_ms, None);
    }
}
