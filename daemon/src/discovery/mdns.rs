//! mDNS discovery.
//!
//! Advertises this node and browses for `_lm-swarm._tcp.local.`. A resolved
//! service becomes a peer only when its TXT record carries a signed beacon
//! and mDNS actually observed an address. The observed address wins over
//! anything inside the beacon. Discovery still does not grant trust.

use crate::discovery::beacon::{peer_from_verified_beacon, Beacon, PeerInfo};
use crate::identity::NodeId;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use std::net::IpAddr;

pub const SERVICE_TYPE: &str = "_lm-swarm._tcp.local.";
/// TXT records larger than this are not published; the peer fetches
/// `/api/node/identity` instead of us inventing a truncated model list.
const MAX_TXT_BEACON: usize = 700;

/// Decode and verify an mDNS TXT beacon. `None` for the address skips the peer.
pub fn peer_from_txt(txt_beacon_b64: &str, observed: Option<IpAddr>) -> Option<PeerInfo> {
    let observed = observed.filter(|ip| !ip.is_unspecified())?;
    let bytes = B64.decode(txt_beacon_b64.trim()).ok()?;
    let beacon = Beacon::from_bytes(&bytes).ok()?;
    peer_from_verified_beacon(&beacon, observed)
}

/// Base64 beacon suitable for a TXT record, or `None` when it would not fit.
pub fn txt_value(beacon: &Beacon) -> Option<String> {
    let bytes = beacon.to_bytes().ok()?;
    let encoded = B64.encode(bytes);
    (encoded.len() <= MAX_TXT_BEACON).then_some(encoded)
}

/// Browse and advertise. Failures are returned to the caller, which logs them
/// and keeps running. This function blocks on the mDNS event loop.
pub async fn run(
    beacon_factory: std::sync::Arc<dyn Fn() -> Option<Beacon> + Send + Sync>,
    self_id: NodeId,
    tx: tokio::sync::mpsc::UnboundedSender<crate::discovery::DiscoveryEvent>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    use crate::discovery::DiscoveryEvent;
    use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

    let daemon = ServiceDaemon::new()?;
    let receiver = daemon.browse(SERVICE_TYPE)?;

    if let Some(beacon) = beacon_factory() {
        if let Some(txt) = txt_value(&beacon) {
            let host = format!("{}.local.", beacon.node_id);
            let info = ServiceInfo::new(
                SERVICE_TYPE,
                &beacon.node_id,
                &host,
                "",
                beacon.api_port,
                &[("beacon", txt.as_str())][..],
            )?;
            daemon.register(info)?;
        } else {
            tracing::warn!("mDNS beacon does not fit in a TXT record; advertising nothing");
        }
    }

    loop {
        let event = tokio::select! {
            biased;
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
            event = receiver.recv_async() => match event {
                Ok(event) => event,
                Err(_) => break,
            },
        };
        let ServiceEvent::ServiceResolved(info) = event else {
            continue;
        };
        if info.get_fullname().contains(&self_id.to_hex()) {
            continue;
        }
        let observed = info.get_addresses().iter().copied().find(|ip| !ip.is_unspecified());
        let Some(txt) = info.get_property_val_str("beacon") else {
            tracing::debug!("mDNS service has no beacon; skipping");
            continue;
        };
        match peer_from_txt(txt, observed) {
            Some(peer) if peer.node_id != self_id => {
                let _ = tx.send(DiscoveryEvent::PeerDiscovered(peer));
            }
            Some(_) => {}
            None => tracing::warn!("mDNS service failed verification or had no address; skipping"),
        }
    }
    Ok(())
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
