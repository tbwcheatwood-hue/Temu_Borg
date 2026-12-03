//! mDNS / DNS-SD discovery (`_lm-swarm._tcp.local.`).
//!
//! Advertises this node with periodic beacon refreshes so signed TXT beacons
//! never go stale, falls back to fetching `/api/node/identity` over HTTP when
//! a node's model list exceeds the TXT limit, and emits per-endpoint events for
//! all valid observed IPv4/IPv6 addresses. Discovery still never grants trust.

use crate::discovery::beacon::{
    peer_from_verified_beacon, Beacon, DiscoveryDiagnostics, DiscoveryEvent, DiscoveryState,
    PeerInfo,
};
use crate::discovery::interfaces::{
    classify_remote_ip, enumerate_interfaces, format_http_origin, SubnetFilter,
};
use crate::identity::NodeId;
use crate::link::DiscoverySource;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tracing::{debug, info, warn};

pub const SERVICE_TYPE: &str = "_lm-swarm._tcp.local.";
/// TXT records larger than this switch to `fetch=1` + `/api/node/identity`
/// instead of inventing a truncated model list.
const MAX_TXT_BEACON: usize = 700;
/// Refresh advertised mDNS TXT beacon well before `MAX_BEACON_AGE` (120s).
const MDNS_REFRESH_INTERVAL: Duration = Duration::from_secs(45);

/// Decode and verify an mDNS TXT beacon. `None` for the address skips the peer.
pub fn peer_from_txt(txt_beacon_b64: &str, observed: Option<IpAddr>) -> Option<PeerInfo> {
    let observed = observed.filter(|ip| !ip.is_unspecified() && !ip.is_multicast())?;
    let bytes = B64.decode(txt_beacon_b64.trim()).ok()?;
    let beacon = Beacon::from_bytes(&bytes).ok()?;
    let mut peer = peer_from_verified_beacon(&beacon, observed)?;
    peer.source = DiscoverySource::Mdns;
    Some(peer)
}

/// Base64 beacon suitable for a TXT record, or `None` when it would not fit.
pub fn txt_value(beacon: &Beacon) -> Option<String> {
    let bytes = beacon.to_bytes().ok()?;
    let encoded = B64.encode(bytes);
    (encoded.len() <= MAX_TXT_BEACON).then_some(encoded)
}

async fn fetch_identity_over_http(
    client: &reqwest::Client,
    ip: IpAddr,
    port: u16,
    expected_node_id: Option<&str>,
) -> Option<PeerInfo> {
    let url = format!("{}/api/node/identity", format_http_origin(ip, port));
    let resp = client.get(&url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    let beacon = Beacon::from_bytes(&bytes).ok()?;
    if let Some(expected) = expected_node_id
        && beacon.node_id != expected
    {
        return None;
    }
    let mut peer = peer_from_verified_beacon(&beacon, ip)?;
    peer.api_port = port;
    peer.source = DiscoverySource::Mdns;
    Some(peer)
}

fn register_mdns_service(
    daemon: &mdns_sd::ServiceDaemon,
    beacon: &Beacon,
) -> anyhow::Result<()> {
    let host = format!("{}.local.", beacon.node_id);
    if let Some(txt) = txt_value(beacon) {
        let info = mdns_sd::ServiceInfo::new(
            SERVICE_TYPE,
            &beacon.node_id,
            &host,
            "",
            beacon.api_port,
            &[("beacon", txt.as_str())][..],
        )?
        .enable_addr_auto();
        daemon.register(info)?;
    } else {
        // Beacon exceeds TXT limit: advertise node_id + fetch=1 so peers fetch
        // the full signed beacon over `/api/node/identity`.
        let info = mdns_sd::ServiceInfo::new(
            SERVICE_TYPE,
            &beacon.node_id,
            &host,
            "",
            beacon.api_port,
            &[("node_id", beacon.node_id.as_str()), ("fetch", "1")][..],
        )?
        .enable_addr_auto();
        daemon.register(info)?;
    }
    Ok(())
}

/// Browse and advertise `_lm-swarm._tcp.local.` with periodic re-registration and
/// multi-address resolution.
pub async fn run(
    beacon_factory: Arc<dyn Fn() -> Option<Beacon> + Send + Sync>,
    self_id: NodeId,
    tx: tokio::sync::mpsc::UnboundedSender<DiscoveryEvent>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    run_with_options(
        beacon_factory,
        self_id,
        SubnetFilter::default(),
        Arc::new(RwLock::new(DiscoveryDiagnostics::default())),
        tx,
        &mut shutdown,
    )
    .await
}

pub async fn run_with_options(
    beacon_factory: Arc<dyn Fn() -> Option<Beacon> + Send + Sync>,
    self_id: NodeId,
    subnet_filter: SubnetFilter,
    diagnostics: Arc<RwLock<DiscoveryDiagnostics>>,
    tx: tokio::sync::mpsc::UnboundedSender<DiscoveryEvent>,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    use mdns_sd::{ServiceDaemon, ServiceEvent};

    let daemon = ServiceDaemon::new()?;
    let receiver = daemon.browse(SERVICE_TYPE)?;
    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()?;

    let mut last_ifaces: HashSet<IpAddr> = enumerate_interfaces().into_iter().map(|i| i.addr).collect();
    if let Some(beacon) = beacon_factory() {
        register_mdns_service(&daemon, &beacon)?;
    }
    if let Ok(mut d) = diagnostics.write() {
        d.mdns_state = DiscoveryState::Active;
    }

    let mut refresh = tokio::time::interval(MDNS_REFRESH_INTERVAL);
    refresh.tick().await;

    // fullname -> (node_id, resolved socket addrs) for clean ServiceRemoved handling.
    let mut resolved_services: HashMap<String, (NodeId, Vec<SocketAddr>)> = HashMap::new();

    loop {
        tokio::select! {
            biased;
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = refresh.tick() => {
                let current_ifaces: HashSet<IpAddr> = enumerate_interfaces().into_iter().map(|i| i.addr).collect();
                if current_ifaces != last_ifaces {
                    debug!("mDNS refreshing registration after interface change");
                    last_ifaces = current_ifaces;
                }
                if let Some(beacon) = beacon_factory()
                    && let Err(e) = register_mdns_service(&daemon, &beacon)
                {
                    warn!(error = %e, "failed to refresh mDNS registration");
                }
            }
            event = receiver.recv_async() => match event {
                Ok(ServiceEvent::ServiceResolved(info)) => {
                    if info.get_fullname().contains(&self_id.to_hex()) {
                        continue;
                    }
                    let local_ifaces = enumerate_interfaces();
                    let observed_ips: Vec<IpAddr> = info
                        .get_addresses()
                        .iter()
                        .copied()
                        .filter(|ip| subnet_filter.allows_ip(*ip))
                        .collect();
                    if observed_ips.is_empty() {
                        continue;
                    }
                    let port = info.get_port();
                    let fullname = info.get_fullname().to_string();
                    let mut emitted_addrs = Vec::new();
                    let mut resolved_node_id: Option<NodeId> = None;

                    if let Some(txt) = info.get_property_val_str("beacon") {
                        for ip in observed_ips {
                            if let Some(mut peer) = peer_from_txt(txt, Some(ip)) {
                                if peer.node_id == self_id {
                                    continue;
                                }
                                let (iface, net_type) = classify_remote_ip(ip, &local_ifaces);
                                peer.interface = iface;
                                peer.network_type = net_type;
                                resolved_node_id = Some(peer.node_id);
                                emitted_addrs.push(SocketAddr::new(ip, peer.api_port));
                                let _ = tx.send(DiscoveryEvent::PeerDiscovered(peer));
                            }
                        }
                    } else if info.get_property_val_str("fetch") == Some("1") && port != 0 {
                        let expected = info.get_property_val_str("node_id");
                        for ip in observed_ips {
                            if let Some(mut peer) = fetch_identity_over_http(&http_client, ip, port, expected).await {
                                if peer.node_id == self_id {
                                    continue;
                                }
                                let (iface, net_type) = classify_remote_ip(ip, &local_ifaces);
                                peer.interface = iface;
                                peer.network_type = net_type;
                                resolved_node_id = Some(peer.node_id);
                                emitted_addrs.push(SocketAddr::new(ip, peer.api_port));
                                let _ = tx.send(DiscoveryEvent::PeerDiscovered(peer));
                            }
                        }
                    } else {
                        debug!(fullname = %fullname, "mDNS service missing beacon and fetch=1; skipping");
                    }

                    if let Some(id) = resolved_node_id && !emitted_addrs.is_empty() {
                        resolved_services.insert(fullname, (id, emitted_addrs));
                    }
                }
                Ok(ServiceEvent::ServiceRemoved(_ty, fullname)) => {
                    if let Some((node_id, addrs)) = resolved_services.remove(&fullname) {
                        for addr in addrs {
                            let _ = tx.send(DiscoveryEvent::EndpointLost(node_id, addr));
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            },
        }
    }
    let _ = daemon.shutdown();
    if let Ok(mut d) = diagnostics.write() {
        d.mdns_state = DiscoveryState::Stopped;
    }
    Ok(())
}

/// Resilient supervisor around mDNS discovery with bounded exponential backoff.
pub async fn run_mdns_supervisor(
    beacon_factory: Arc<dyn Fn() -> Option<Beacon> + Send + Sync>,
    self_id: NodeId,
    subnet_filter: SubnetFilter,
    diagnostics: Arc<RwLock<DiscoveryDiagnostics>>,
    tx: tokio::sync::mpsc::UnboundedSender<DiscoveryEvent>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut attempt: u32 = 0;
    loop {
        if *shutdown.borrow() {
            break;
        }
        match run_with_options(
            Arc::clone(&beacon_factory),
            self_id,
            subnet_filter.clone(),
            Arc::clone(&diagnostics),
            tx.clone(),
            &mut shutdown,
        )
        .await
        {
            Ok(()) => {
                if *shutdown.borrow() {
                    break;
                }
                info!("mDNS discovery exited; restarting");
            }
            Err(e) => {
                attempt = attempt.saturating_add(1);
                let backoff_secs = (1u64 << attempt.min(5)).min(30);
                if let Ok(mut d) = diagnostics.write() {
                    d.mdns_state = DiscoveryState::Recovering;
                    d.recovery_restarts = d.recovery_restarts.saturating_add(1);
                    d.last_error = Some(format!("mDNS error: {e}"));
                }
                warn!(error = %e, retry_secs = backoff_secs, "mDNS discovery failed; retrying");
                tokio::select! {
                    biased;
                    result = shutdown.changed() => {
                        if result.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                }
            }
        }
    }
    if let Ok(mut d) = diagnostics.write() {
        d.mdns_state = DiscoveryState::Stopped;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::build_own_beacon;
    use crate::identity::NodeIdentity;

    fn beacon() -> Beacon {
        let ident = NodeIdentity::generate("mdns".into()).unwrap();
        build_own_beacon(
            ident.id(),
            ident.public_key_hex(),
            "mdns".into(),
            8080,
            vec!["m".into()],
            None,
            None,
            None,
            0,
            1234,
            &ident.signing_key().unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn txt_round_trip_uses_the_observed_address() {
        let beacon = beacon();
        let txt = txt_value(&beacon).unwrap();
        let observed: IpAddr = "10.9.8.7".parse().unwrap();
        let peer = peer_from_txt(&txt, Some(observed)).unwrap();
        assert_eq!(peer.address, observed);
        assert_eq!(peer.api_port, 8080);
        assert_eq!(peer.models, vec!["m"]);
        assert_eq!(peer.source, DiscoverySource::Mdns);
    }

    #[test]
    fn tampered_or_addressless_announcements_are_rejected() {
        let beacon = beacon();
        let txt = txt_value(&beacon).unwrap();
        assert!(peer_from_txt(&txt, None).is_none());
        assert!(peer_from_txt(&txt, Some("0.0.0.0".parse().unwrap())).is_none());
        assert!(peer_from_txt("not-base64", Some("10.0.0.1".parse().unwrap())).is_none());
        let mut bad = beacon.clone();
        bad.sig = "00".repeat(32);
        let bad_txt = txt_value(&bad).unwrap();
        assert!(peer_from_txt(&bad_txt, Some("10.0.0.1".parse().unwrap())).is_none());
    }
}
