//! UDP broadcast-based LAN peer discovery.
//!
//! Each node periodically broadcasts a small beacon containing its identity,
//! listen address, model summary, and hardware summary. Peers that broadcast
//! on the same subnet are discovered without manual IP entry.
//!
//! Every beacon is signed with the node's Ed25519 key and the advertised
//! address is ignored in favour of the packet's source address, so a forged
//! or replayed beacon is dropped rather than trusted. Discovery still never
//! implies trust: a discovered peer is only schedulable once an operator
//! approves it.

use crate::identity::{NodeId, sign_hex, verify_signed};
use anyhow::{Context, Result};
use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

/// Upper bound on the in-memory peer table (memory-safety against floods).
const MAX_PEERS: usize = 256;
/// Beacons older or further in the future than this are dropped as replays.
const MAX_BEACON_AGE: Duration = Duration::from_secs(120);
/// One datagram at a time; large model inventories fit comfortably.
const RECV_BUFFER: usize = 64 * 1024;

fn default_inference_port() -> u16 {
    1234
}

/// Which signed shape produced this beacon. Older peers omit fields that were
/// added later; verification has to use the shape that was actually signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum BeaconWire {
    #[default]
    Current,
    WithoutInferencePort,
    WithoutRpcPort,
}

/// UDP discovery beacon payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Beacon {
    pub node_id: String,
    /// Hex Ed25519 public key. `node_id` must equal SHA-256 of it.
    pub pub_key: String,
    pub name: String,
    /// Port of the node's gateway (signed node API).
    pub api_port: u16,
    pub models: Vec<String>,
    pub gpu_vendor: Option<String>,
    pub vram_total_bytes: Option<u64>,
    pub vram_used_bytes: Option<u64>,
    /// llama.cpp `rpc-server` port. `0` means this node is not serving RPC.
    #[serde(default)]
    pub rpc_port: u16,
    /// LM Studio port. Missing on an older beacon means 1234.
    #[serde(default = "default_inference_port")]
    pub inference_port: u16,
    pub timestamp: i64,
    /// Hex Ed25519 signature over the canonical JSON of every other field
    /// (with `sig` empty).
    pub sig: String,
    /// Set from the JSON that arrived. In-memory beacons use the current shape.
    #[serde(skip)]
    wire: BeaconWire,
}

impl Beacon {
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let value: serde_json::Value = serde_json::from_slice(bytes)?;
        let mut beacon: Self = serde_json::from_value(value.clone())?;
        let has_rpc = value.get("rpc_port").is_some();
        let has_inference = value.get("inference_port").is_some();
        beacon.wire = if !has_rpc {
            BeaconWire::WithoutRpcPort
        } else if !has_inference {
            BeaconWire::WithoutInferencePort
        } else {
            BeaconWire::Current
        };
        Ok(beacon)
    }

    fn signing_bytes(&self) -> Result<Vec<u8>> {
        match self.wire {
            BeaconWire::Current => {
                let mut unsigned = self.clone();
                unsigned.sig.clear();
                Ok(serde_json::to_vec(&unsigned)?)
            }
            BeaconWire::WithoutInferencePort => Ok(serde_json::to_vec(&self.legacy_inference(""))?),
            BeaconWire::WithoutRpcPort => Ok(serde_json::to_vec(&self.legacy_rpc(""))?),
        }
    }

    /// Sign this beacon in place.
    pub fn sign(&mut self, signing_key: &SigningKey) -> Result<()> {
        let bytes = self.signing_bytes()?;
        self.sig = sign_hex(signing_key, &bytes);
        Ok(())
    }

    /// True when the signature is valid and `node_id` is derived from `pub_key`.
    pub fn verify(&self) -> bool {
        let Ok(bytes) = self.signing_bytes() else {
            return false;
        };
        NodeId::try_from(self.node_id.as_str())
            .map(|id| verify_signed(&id, &self.pub_key, &self.sig, &bytes))
            .unwrap_or(false)
    }

    fn legacy_inference<'a>(&'a self, sig: &'a str) -> BeaconWithoutInference<'a> {
        BeaconWithoutInference {
            node_id: &self.node_id,
            pub_key: &self.pub_key,
            name: &self.name,
            api_port: self.api_port,
            models: &self.models,
            gpu_vendor: self.gpu_vendor.as_deref(),
            vram_total_bytes: self.vram_total_bytes,
            vram_used_bytes: self.vram_used_bytes,
            rpc_port: self.rpc_port,
            timestamp: self.timestamp,
            sig,
        }
    }

    fn legacy_rpc<'a>(&'a self, sig: &'a str) -> BeaconWithoutRpc<'a> {
        BeaconWithoutRpc {
            node_id: &self.node_id,
            pub_key: &self.pub_key,
            name: &self.name,
            api_port: self.api_port,
            models: &self.models,
            gpu_vendor: self.gpu_vendor.as_deref(),
            vram_total_bytes: self.vram_total_bytes,
            vram_used_bytes: self.vram_used_bytes,
            timestamp: self.timestamp,
            sig,
        }
    }
}

/// Signed shape from before `inference_port` was added. Field order is the
/// order those builds signed.
#[derive(Serialize)]
struct BeaconWithoutInference<'a> {
    node_id: &'a str,
    pub_key: &'a str,
    name: &'a str,
    api_port: u16,
    models: &'a [String],
    gpu_vendor: Option<&'a str>,
    vram_total_bytes: Option<u64>,
    vram_used_bytes: Option<u64>,
    rpc_port: u16,
    timestamp: i64,
    sig: &'a str,
}

/// Signed shape from before `rpc_port` was added.
#[derive(Serialize)]
struct BeaconWithoutRpc<'a> {
    node_id: &'a str,
    pub_key: &'a str,
    name: &'a str,
    api_port: u16,
    models: &'a [String],
    gpu_vendor: Option<&'a str>,
    vram_total_bytes: Option<u64>,
    vram_used_bytes: Option<u64>,
    timestamp: i64,
    sig: &'a str,
}


/// A discovered peer.
#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub node_id: NodeId,
    pub name: String,
    /// Where the beacon arrived from; a beacon never states its own address.
    pub address: IpAddr,
    pub api_port: u16,
    pub models: Vec<String>,
    pub gpu_vendor: Option<String>,
    pub vram_total_bytes: Option<u64>,
    pub vram_used_bytes: Option<u64>,
    pub rpc_port: u16,
    /// LM Studio port taken from the signed beacon. `0` is treated as 1234.
    pub inference_port: u16,
    /// Signature of the beacon that produced this peer. A repeat is a replay.
    pub sig: String,
    pub last_seen: Instant,
}

impl PeerInfo {
    pub fn expired(&self, timeout: Duration) -> bool {
        self.last_seen.elapsed() > timeout
    }
}

/// Events emitted by the discovery task.
#[derive(Debug, Clone)]
pub enum DiscoveryEvent {
    PeerDiscovered(PeerInfo),
    PeerLost(NodeId),
}

/// Factory that builds the node's own current beacon (refreshed each tick).
pub type BeaconFactory = Box<dyn Fn() -> Option<Beacon> + Send + Sync>;

/// UDP-based discovery: broadcasts own beacon, listens for peers.
pub struct UdpDiscovery {
    socket: tokio::net::UdpSocket,
    self_id: NodeId,
    peers: HashMap<NodeId, PeerInfo>,
    broadcast_interval: Duration,
    peer_timeout: Duration,
    build_beacon: BeaconFactory,
    broadcast_addr: SocketAddr,
}

impl UdpDiscovery {
    pub async fn new(
        self_id: NodeId,
        bind_addr: SocketAddr,
        broadcast_addr: SocketAddr,
        interval: Duration,
        peer_timeout: Duration,
        build_beacon: BeaconFactory,
    ) -> Result<Self> {
        let socket = bind_discovery_socket(bind_addr)?;
        Ok(Self {
            socket,
            self_id,
            peers: HashMap::new(),
            broadcast_interval: interval,
            peer_timeout,
            build_beacon,
            broadcast_addr,
        })
    }

    pub fn peers(&self) -> Vec<PeerInfo> {
        self.peers.values().cloned().collect()
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.socket.local_addr().context("reading discovery socket address")
    }

    /// Run the discovery loop: send beacons and process incoming packets.
    pub async fn run(
        mut self,
        tx: tokio::sync::mpsc::UnboundedSender<DiscoveryEvent>,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut interval = tokio::time::interval(self.broadcast_interval);
        let mut buf = vec![0u8; RECV_BUFFER];
        loop {
            tokio::select! {
                biased;
                result = shutdown.changed() => {
                    if result.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    if let Some(beacon) = (self.build_beacon)()
                        && let Err(e) = self.send_beacon(&beacon).await {
                            warn!(error = %e, "failed to send discovery beacon");
                        }
                    for event in self.expire_peers() {
                        let _ = tx.send(event);
                    }
                }
                received = self.socket.recv_from(&mut buf) => match received {
                    Ok((n, addr)) => {
                        let beacon: Beacon = match Beacon::from_bytes(&buf[..n]) {
                            Ok(b) => b,
                            Err(e) => {
                                debug!(error = %e, %addr, "ignoring malformed beacon");
                                continue;
                            }
                        };
                        if let Some(event) = self.ingest(beacon, addr) {
                            let _ = tx.send(event);
                        }
                    }
                    Err(e) => debug!(error = %e, "discovery recv error"),
                },
            }
        }
    }

    async fn send_beacon(&self, beacon: &Beacon) -> Result<()> {
        let bytes = beacon.to_bytes()?;
        self.socket
            .send_to(&bytes, self.broadcast_addr)
            .await
            .context("sending beacon")?;
        Ok(())
    }

    fn ingest(&mut self, beacon: Beacon, addr: SocketAddr) -> Option<DiscoveryEvent> {
        // Our own broadcast can come back to us on some interfaces.
        if beacon.node_id == self.self_id.to_hex() {
            return None;
        }
        let node_id = NodeId::try_from(beacon.node_id.as_str()).ok()?;
        let age = chrono::Utc::now().timestamp() - beacon.timestamp;
        if age.unsigned_abs() > MAX_BEACON_AGE.as_secs() {
            debug!(peer = %node_id, "dropping stale or future-dated beacon");
            return None;
        }
        if !beacon.verify() {
            warn!(peer = %node_id, %addr, "rejecting beacon with invalid signature");
            return None;
        }
        // The address is taken from the packet, never from beacon content.
        let address = addr.ip();
        if address.is_unspecified() {
            return None;
        }

        // Bound memory: evict the stalest peer once the table is full.
        if !self.peers.contains_key(&node_id) && self.peers.len() >= MAX_PEERS {
            let oldest = self
                .peers
                .iter()
                .min_by_key(|(_, p)| p.last_seen)
                .map(|(id, _)| *id);
            if let Some(oldest) = oldest {
                self.peers.remove(&oldest);
            }
        }

        let previous = self.peers.get(&node_id).cloned();
        let changed = previous.as_ref().is_none_or(|p| {
            p.address != address
                || p.api_port != beacon.api_port
                || p.name != beacon.name
                || p.models != beacon.models
                || p.gpu_vendor != beacon.gpu_vendor
                || p.vram_total_bytes != beacon.vram_total_bytes
                || p.vram_used_bytes != beacon.vram_used_bytes
                || p.rpc_port != beacon.rpc_port
                || p.inference_port != beacon.inference_port
        });
        let peer = PeerInfo {
            node_id,
            name: beacon.name,
            address,
            api_port: beacon.api_port,
            models: beacon.models,
            gpu_vendor: beacon.gpu_vendor,
            vram_total_bytes: beacon.vram_total_bytes,
            vram_used_bytes: beacon.vram_used_bytes,
            rpc_port: beacon.rpc_port,
            inference_port: beacon.inference_port,
            sig: beacon.sig.clone(),
            last_seen: Instant::now(),
        };
        self.peers.insert(node_id, peer.clone());
        // Announce on first sight and whenever something routing-relevant
        // changed, so a restarted or moved peer is picked up again.
        changed.then_some(DiscoveryEvent::PeerDiscovered(peer))
    }

    fn expire_peers(&mut self) -> Vec<DiscoveryEvent> {
        let expired: Vec<NodeId> = self
            .peers
            .iter()
            .filter(|(_, p)| p.expired(self.peer_timeout))
            .map(|(id, _)| *id)
            .collect();
        expired
            .iter()
            .map(|id| {
                self.peers.remove(id);
                DiscoveryEvent::PeerLost(*id)
            })
            .collect()
    }
}

/// Bind the beacon socket. On Unix, `SO_REUSEADDR` and `SO_REUSEPORT` let two
/// nodes on one machine both receive the same broadcast port.
fn bind_discovery_socket(bind_addr: SocketAddr) -> Result<tokio::net::UdpSocket> {
    #[cfg(unix)]
    {
        use std::os::fd::FromRawFd;
        let domain = if bind_addr.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 };
        let fd = unsafe { libc::socket(domain, libc::SOCK_DGRAM, 0) };
        if fd < 0 {
            anyhow::bail!("opening UDP socket: {}", std::io::Error::last_os_error());
        }
        let yes: libc::c_int = 1;
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                &yes as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEPORT,
                &yes as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        if let Err(error) = bind_fd(fd, bind_addr) {
            unsafe { libc::close(fd) };
            anyhow::bail!("binding UDP discovery socket to {bind_addr}: {error}");
        }
        let socket = unsafe { std::net::UdpSocket::from_raw_fd(fd) };
        socket.set_broadcast(true).context("enabling broadcast on UDP socket")?;
        socket.set_nonblocking(true).context("setting discovery socket nonblocking")?;
        return tokio::net::UdpSocket::from_std(socket).context("converting discovery socket");
    }
    #[cfg(not(unix))]
    {
        let socket = std::net::UdpSocket::bind(bind_addr)
            .with_context(|| format!("binding UDP discovery socket to {bind_addr}"))?;
        socket.set_broadcast(true).context("enabling broadcast on UDP socket")?;
        socket.set_nonblocking(true).context("setting discovery socket nonblocking")?;
        tokio::net::UdpSocket::from_std(socket).context("converting discovery socket")
    }
}

#[cfg(unix)]
fn bind_fd(fd: libc::c_int, addr: SocketAddr) -> std::io::Result<()> {
    let result = match addr {
        SocketAddr::V4(addr) => {
            let storage = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: addr.port().to_be(),
                sin_addr: libc::in_addr { s_addr: u32::from(*addr.ip()).to_be() },
                sin_zero: [0; 8],
            };
            unsafe {
                libc::bind(
                    fd,
                    &storage as *const libc::sockaddr_in as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        SocketAddr::V6(addr) => {
            let storage = libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: addr.port().to_be(),
                sin6_flowinfo: addr.flowinfo(),
                sin6_addr: libc::in6_addr { s6_addr: addr.ip().octets() },
                sin6_scope_id: addr.scope_id(),
            };
            unsafe {
                libc::bind(
                    fd,
                    &storage as *const libc::sockaddr_in6 as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };
    if result == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// Build and sign a beacon describing this node. `None` when the node has no
/// signing key (an unsigned beacon would be rejected by every peer anyway).
pub fn build_own_beacon(
    node_id: NodeId,
    pub_key_hex: String,
    name: String,
    api_port: u16,
    models: Vec<String>,
    gpu_vendor: Option<String>,
    vram_total: Option<u64>,
    vram_used: Option<u64>,
    rpc_port: u16,
    inference_port: u16,
    signing_key: &SigningKey,
) -> Result<Beacon> {
    let mut beacon = Beacon {
        node_id: node_id.to_hex(),
        pub_key: pub_key_hex,
        name,
        api_port,
        models,
        gpu_vendor,
        vram_total_bytes: vram_total,
        vram_used_bytes: vram_used,
        rpc_port,
        inference_port,
        timestamp: chrono::Utc::now().timestamp(),
        sig: String::new(),
        wire: BeaconWire::Current,
    };
    beacon.sign(signing_key)?;
    Ok(beacon)
}

/// A beacon is a peer only when its signature checks out. The address is the
/// one the packet or connection was observed on, never a field inside the beacon.
pub fn peer_from_verified_beacon(beacon: &Beacon, observed: IpAddr) -> Option<PeerInfo> {
    if observed.is_unspecified() || !beacon.verify() {
        return None;
    }
    let node_id = NodeId::try_from(beacon.node_id.as_str()).ok()?;
    Some(PeerInfo {
        node_id,
        name: beacon.name.clone(),
        address: observed,
        api_port: beacon.api_port,
        models: beacon.models.clone(),
        gpu_vendor: beacon.gpu_vendor.clone(),
        vram_total_bytes: beacon.vram_total_bytes,
        vram_used_bytes: beacon.vram_used_bytes,
        rpc_port: beacon.rpc_port,
        inference_port: beacon.inference_port,
        sig: beacon.sig.clone(),
        last_seen: Instant::now(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::NodeIdentity;
    use std::net::IpAddr;

    fn signed_beacon(ident: &NodeIdentity, _addr: &str) -> Beacon {
        build_own_beacon(
            ident.id(),
            ident.public_key_hex(),
            "alpha".into(),
            8080,
            vec!["llama-3.1-8b".into()],
            Some("nvidia".into()),
            Some(8_000_000_000),
            Some(1_000_000_000),
            0,
            1234,
            &ident.signing_key().unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn signed_beacon_round_trips_and_verifies() {
        let ident = NodeIdentity::generate("alpha".into()).unwrap();
        let b = signed_beacon(&ident, "10.0.0.5:9100");
        let bytes = b.to_bytes().unwrap();
        let b2 = Beacon::from_bytes(&bytes).unwrap();
        assert_eq!(b2.name, "alpha");
        assert_eq!(b2.models, vec!["llama-3.1-8b"]);
        assert!(b2.verify());
    }

    #[test]
    fn tampered_beacon_fails_verification() {
        let ident = NodeIdentity::generate("alpha".into()).unwrap();
        let mut b = signed_beacon(&ident, "10.0.0.5:9100");
        b.models = vec!["evil-model".into()];
        assert!(!b.verify());
        let mut other = signed_beacon(&ident, "10.0.0.5:9100");
        other.name = "impersonator".into();
        assert!(!other.verify());
    }

    #[test]
    fn unsigned_beacon_fails_verification() {
        let ident = NodeIdentity::generate("alpha".into()).unwrap();
        let mut b = signed_beacon(&ident, "10.0.0.5:9100");
        b.sig.clear();
        assert!(!b.verify());
    }

    #[test]
    fn peer_expiry() {
        let id = NodeId::from_bytes([4u8; 32]);
        let addr: IpAddr = "10.0.0.5".parse().unwrap();
        let p = PeerInfo {
            node_id: id,
            name: "beta".into(),
            address: addr,
            api_port: 8080,
            models: vec![],
            gpu_vendor: None,
            vram_total_bytes: None,
            vram_used_bytes: None,
            rpc_port: 0,
            inference_port: 1234,
            sig: "peer-expiry".into(),
            last_seen: Instant::now() - Duration::from_secs(60),
        };
        assert!(p.expired(Duration::from_secs(30)));
        assert!(!p.expired(Duration::from_secs(120)));
    }

    #[test]
    fn beacon_has_fields() {
        let ident = NodeIdentity::generate("gamma".into()).unwrap();
        let _addr: SocketAddr = "10.0.0.1:9100".parse().unwrap();
        let b = signed_beacon(&ident, "10.0.0.1:9100");
        assert_eq!(b.name, "alpha");
        assert_eq!(b.api_port, 8080);
    }

    #[test]
    fn verified_beacon_uses_the_observed_address_only() {
        let ident = NodeIdentity::generate("alpha".into()).unwrap();
        let beacon = signed_beacon(&ident, "10.0.0.5:9100");
        let observed: IpAddr = "192.168.9.9".parse().unwrap();
        let peer = peer_from_verified_beacon(&beacon, observed).unwrap();
        assert_eq!(peer.address, observed);
        assert_eq!(peer.vram_total_bytes, Some(8_000_000_000));
        assert!(peer_from_verified_beacon(&beacon, "0.0.0.0".parse().unwrap()).is_none());
        let mut tampered = beacon.clone();
        tampered.name = "nope".into();
        assert!(peer_from_verified_beacon(&tampered, observed).is_none());
    }

    #[test]
    fn an_older_beacon_without_inference_port_still_verifies_as_1234() {
        let ident = NodeIdentity::generate("old".into()).unwrap();
        let mut beacon = signed_beacon(&ident, "10.0.0.5:9100");
        beacon.wire = BeaconWire::WithoutInferencePort;
        beacon.sign(&ident.signing_key().unwrap()).unwrap();
        let bytes = serde_json::to_vec(&beacon.legacy_inference(&beacon.sig)).unwrap();
        assert!(!bytes.windows(15).any(|w| w == b"inference_port"));
        let parsed = Beacon::from_bytes(&bytes).unwrap();
        assert!(parsed.verify());
        assert_eq!(parsed.inference_port, 1234);
        let peer = peer_from_verified_beacon(&parsed, "10.1.1.1".parse().unwrap()).unwrap();
        assert_eq!(peer.inference_port, 1234);
    }
}
