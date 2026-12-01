//! UDP broadcast-based LAN peer discovery.
//!
//! Each node periodically broadcasts a small beacon containing its identity,
//! listen address, model summary, and hardware summary. Peers that broadcast
//! on the same subnet are discovered without manual IP entry.

use crate::identity::NodeId;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};
use tokio::time::sleep;
use tracing::{debug, warn};

/// UDP discovery beacon payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Beacon {
    pub node_id: String,
    pub name: String,
    pub listen_addr: String,
    pub models: Vec<String>,
    pub gpu_vendor: Option<String>,
    pub vram_total_bytes: Option<u64>,
    pub vram_used_bytes: Option<u64>,
    pub timestamp: i64,
}

impl Beacon {
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Ok(serde_json::from_slice(bytes)?)
    }
}

/// A discovered peer.
#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub node_id: NodeId,
    pub name: String,
    pub listen_addr: SocketAddr,
    pub models: Vec<String>,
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
pub type BeaconFactory = Box<dyn Fn() -> Beacon + Send + Sync>;

/// UDP-based discovery: broadcasts own beacon, listens for peers.
pub struct UdpDiscovery {
    socket: std::net::UdpSocket,
    peers: HashMap<NodeId, PeerInfo>,
    broadcast_interval: Duration,
    peer_timeout: Duration,
    build_beacon: BeaconFactory,
    broadcast_addr: SocketAddr,
}

impl UdpDiscovery {
    pub fn new(
        listen_addr: SocketAddr,
        broadcast_addr: SocketAddr,
        interval: Duration,
        peer_timeout: Duration,
        build_beacon: BeaconFactory,
    ) -> Result<Self> {
        let socket = std::net::UdpSocket::bind(listen_addr)
            .with_context(|| format!("binding UDP discovery socket to {listen_addr}"))?;
        socket.set_broadcast(true).context("enabling broadcast on UDP socket")?;
        socket
            .set_read_timeout(Some(Duration::from_millis(200)))
            .context("setting UDP read timeout")?;
        Ok(Self {
            socket,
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

    pub fn peer_by_id(&self, node_id: &NodeId) -> Option<&PeerInfo> {
        self.peers.get(node_id)
    }

    /// Run the discovery loop: send beacons and process incoming packets.
    pub async fn run(mut self, mut tx: tokio::sync::mpsc::UnboundedSender<DiscoveryEvent>) {
        let mut interval = tokio::time::interval(self.broadcast_interval);
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let beacon = (self.build_beacon)();
                    if let Err(e) = self.send_beacon(&beacon) {
                        warn!(error = %e, "failed to send discovery beacon");
                    }
                    self.expire_peers(&mut tx);
                }
                result = futures_util::future::ready(self.recv_once()) => {
                    match result {
                        Ok(Some((peer, addr))) => {
                            if let Some(event) = self.ingest(peer, addr) {
                                let _ = tx.send(event);
                            }
                        }
                        Ok(None) => {}, // timeout, no packet
                        Err(e) => debug!(error = %e, "discovery recv error"),
                    }
                }
            }
        }
    }

    fn send_beacon(&self, beacon: &Beacon) -> Result<()> {
        let bytes = beacon.to_bytes()?;
        self.socket
            .send_to(&bytes, self.broadcast_addr)
            .context("sending beacon")?;
        Ok(())
    }

    fn recv_once(&self) -> Result<Option<(Beacon, SocketAddr)>> {
        let mut buf = [0u8; 4096];
        match self.socket.recv_from(&mut buf) {
            Ok((n, addr)) => {
                let beacon = Beacon::from_bytes(&buf[..n])?;
                Ok(Some((beacon, addr)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn ingest(&mut self, beacon: Beacon, _addr: SocketAddr) -> Option<DiscoveryEvent> {
        let node_id = match NodeId::try_from(beacon.node_id.as_str()) {
            Ok(id) => id,
            Err(_) => return None,
        };
        let listen_addr: SocketAddr = beacon.listen_addr.parse().ok()?;
        let is_new = !self.peers.contains_key(&node_id);
        self.peers.insert(
            node_id,
            PeerInfo {
                node_id,
                name: beacon.name,
                listen_addr,
                models: beacon.models,
                last_seen: Instant::now(),
            },
        );
        if is_new {
            Some(DiscoveryEvent::PeerDiscovered(self.peers[&node_id].clone()))
        } else {
            None
        }
    }

    fn expire_peers(&mut self, tx: &mut tokio::sync::mpsc::UnboundedSender<DiscoveryEvent>) {
        let expired: Vec<NodeId> = self
            .peers
            .iter()
            .filter(|(_, p)| p.expired(self.peer_timeout))
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            self.peers.remove(&id);
            let _ = tx.send(DiscoveryEvent::PeerLost(id));
        }
    }
}

/// Build a beacon from the node's own state (static helper).
pub fn build_own_beacon(
    node_id: NodeId,
    name: String,
    listen_addr: SocketAddr,
    models: Vec<String>,
    gpu_vendor: Option<String>,
    vram_total: Option<u64>,
    vram_used: Option<u64>,
) -> Beacon {
    Beacon {
        node_id: node_id.to_hex(),
        name,
        listen_addr: listen_addr.to_string(),
        models,
        gpu_vendor,
        vram_total_bytes: vram_total,
        vram_used_bytes: vram_used,
        timestamp: chrono::Utc::now().timestamp(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn beacon_serialization_round_trip() {
        let b = Beacon {
            node_id: "deadbeef".repeat(8),
            name: "alpha".into(),
            listen_addr: "10.0.0.5:9100".into(),
            models: vec!["llama-3.1-8b".into()],
            gpu_vendor: Some("nvidia".into()),
            vram_total_bytes: Some(8_000_000_000),
            vram_used_bytes: Some(1_000_000_000),
            timestamp: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64,
        };
        let bytes = b.to_bytes().unwrap();
        let b2 = Beacon::from_bytes(&bytes).unwrap();
        assert_eq!(b.name, b2.name);
        assert_eq!(b.models, b2.models);
    }

    #[test]
    fn peer_expiry() {
        let id = NodeId::from_bytes([4u8; 32]);
        let addr: SocketAddr = "10.0.0.5:9100".parse().unwrap();
        let p = PeerInfo {
            node_id: id,
            name: "beta".into(),
            listen_addr: addr,
            models: vec![],
            last_seen: Instant::now() - Duration::from_secs(60),
        };
        assert!(p.expired(Duration::from_secs(30)));
        assert!(!p.expired(Duration::from_secs(120)));
    }

    #[test]
    fn build_beacon_has_fields() {
        let id = NodeId::from_bytes([5u8; 32]);
        let addr: SocketAddr = "10.0.0.1:9100".parse().unwrap();
        let b = build_own_beacon(id, "gamma".into(), addr, vec![], None, None, None);
        assert_eq!(b.name, "gamma");
        assert_eq!(b.listen_addr, "10.0.0.1:9100");
        let ip: IpAddr = Ipv4Addr::new(10, 0, 0, 1).into();
        assert!(b.listen_addr.starts_with(&ip.to_string()));
    }
}
