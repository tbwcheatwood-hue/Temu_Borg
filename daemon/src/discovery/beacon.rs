//! UDP broadcast & multicast LAN peer discovery.
//!
//! Each node periodically broadcasts/multicasts a small signed beacon containing
//! its identity, listen ports, model summary, and hardware summary across active
//! local interfaces. Every beacon is signed with the node's Ed25519 key and
//! the advertised address is ignored in favour of the packet's observed source
//! address, so a forged or replayed beacon is dropped rather than trusted.
//! Discovery still never implies trust: a discovered peer is only schedulable
//! once an operator approves it.

use crate::data::limit::RateLimiter;
use crate::discovery::interfaces::{
    broadcast_targets, classify_remote_ip, enumerate_interfaces, multicast_v4_interfaces,
    multicast_v6_interfaces, LocalInterface, NetworkType, SubnetFilter,
};
use crate::identity::{sign_hex, verify_signed, NodeId};
use crate::link::DiscoverySource;
use anyhow::{Context, Result};
use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Upper bound on unique peer identities in the in-memory discovery table.
pub const MAX_PEERS: usize = 256;
/// Upper bound on distinct `(ip, api_port)` endpoints tracked per peer.
pub const MAX_ENDPOINTS_PER_PEER: usize = 8;
/// Beacons older or further in the future than this are dropped as replays.
pub const MAX_BEACON_AGE: Duration = Duration::from_secs(120);
/// Maximum accepted UDP beacon datagram size.
pub const MAX_BEACON_BYTES: usize = 16 * 1024;
/// Maximum model entries accepted in one discovery beacon.
pub const MAX_BEACON_MODELS: usize = 256;
/// Maximum node display name length accepted in one discovery beacon.
pub const MAX_BEACON_NAME_LEN: usize = 128;
/// One datagram at a time (plus 1 byte to detect truncation/oversize).
const RECV_BUFFER: usize = MAX_BEACON_BYTES + 1024;

fn default_inference_port() -> u16 {
    1234
}

/// Runtime state of a discovery subsystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryState {
    #[default]
    Initializing,
    Active,
    Degraded,
    Recovering,
    Stopped,
}

/// Live diagnostics for UDP broadcast, multicast, IPv6, and mDNS discovery.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiscoveryDiagnostics {
    pub udp_state: DiscoveryState,
    pub multicast_v4_state: DiscoveryState,
    pub ipv6_state: DiscoveryState,
    pub mdns_state: DiscoveryState,
    #[serde(default)]
    pub tailscale_state: DiscoveryState,
    pub active_broadcast_targets: Vec<String>,
    pub active_multicast_v4_interfaces: Vec<String>,
    pub active_multicast_v6_interfaces: Vec<String>,
    pub packets_received: u64,
    pub packets_sent: u64,
    pub dropped_rate_limited: u64,
    pub dropped_oversized: u64,
    pub dropped_malformed: u64,
    pub dropped_invalid_sig: u64,
    pub dropped_unauthorized_subnet: u64,
    pub interface_refreshes: u64,
    pub recovery_restarts: u64,
    pub last_error: Option<String>,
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
        if bytes.len() > MAX_BEACON_BYTES {
            anyhow::bail!("beacon exceeds {MAX_BEACON_BYTES} bytes");
        }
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

    /// Check timestamp freshness and field length bounds.
    pub fn within_bounds(&self) -> bool {
        if self.name.is_empty() || self.name.len() > MAX_BEACON_NAME_LEN {
            return false;
        }
        if self.models.len() > MAX_BEACON_MODELS {
            return false;
        }
        let age = chrono::Utc::now().timestamp() - self.timestamp;
        age.unsigned_abs() <= MAX_BEACON_AGE.as_secs()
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

/// A discovered peer endpoint.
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
    pub source: DiscoverySource,
    pub interface: Option<String>,
    pub network_type: NetworkType,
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
    EndpointLost(NodeId, SocketAddr),
    PeerLost(NodeId),
}

/// Factory that builds the node's own current beacon (refreshed each tick).
pub type BeaconFactory = Box<dyn Fn() -> Option<Beacon> + Send + Sync>;

/// Options controlling multi-interface broadcast, IPv4/IPv6 multicast, and filtering.
#[derive(Clone)]
pub struct UdpDiscoveryOptions {
    pub subnet_filter: SubnetFilter,
    pub multi_interface: bool,
    pub multicast: bool,
    pub multicast_v4_addr: Ipv4Addr,
    pub multicast_v6_addr: Ipv6Addr,
    pub ipv6: bool,
    pub max_packets_per_sec_per_ip: u32,
    pub diagnostics: Arc<RwLock<DiscoveryDiagnostics>>,
}

impl Default for UdpDiscoveryOptions {
    fn default() -> Self {
        Self {
            subnet_filter: SubnetFilter::default(),
            multi_interface: false,
            multicast: false,
            multicast_v4_addr: Ipv4Addr::new(239, 255, 91, 1),
            multicast_v6_addr: Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0x9101),
            ipv6: false,
            max_packets_per_sec_per_ip: 20,
            diagnostics: Arc::new(RwLock::new(DiscoveryDiagnostics::default())),
        }
    }
}

/// UDP-based discovery: broadcasts/multicasts own beacon, listens on IPv4 & IPv6.
pub struct UdpDiscovery {
    socket: tokio::net::UdpSocket,
    socket_v6: Option<tokio::net::UdpSocket>,
    self_id: NodeId,
    /// Multi-endpoint cache keyed by `(node_id, source_ip, api_port)`.
    endpoints: HashMap<(NodeId, IpAddr, u16), PeerInfo>,
    broadcast_interval: Duration,
    peer_timeout: Duration,
    build_beacon: BeaconFactory,
    broadcast_addr: SocketAddr,
    bind_port: u16,
    options: UdpDiscoveryOptions,
    rate_limiter: RateLimiter,
    local_interfaces: Vec<LocalInterface>,
    joined_v4_multicast: HashSet<Ipv4Addr>,
    joined_v6_multicast: HashSet<u32>,
}

impl UdpDiscovery {
    /// Create a UDP discovery instance bound to `bind_addr` using simple broadcast mode
    /// (suitable for isolated tests or legacy callers).
    pub async fn new(
        self_id: NodeId,
        bind_addr: SocketAddr,
        broadcast_addr: SocketAddr,
        interval: Duration,
        peer_timeout: Duration,
        build_beacon: BeaconFactory,
    ) -> Result<Self> {
        Self::with_options(
            self_id,
            bind_addr,
            broadcast_addr,
            interval,
            peer_timeout,
            build_beacon,
            UdpDiscoveryOptions::default(),
        )
        .await
    }

    /// Create a UDP discovery instance with multi-interface broadcast, IPv4/IPv6 multicast,
    /// subnet filtering, and flood rate limiting.
    pub async fn with_options(
        self_id: NodeId,
        bind_addr: SocketAddr,
        broadcast_addr: SocketAddr,
        interval: Duration,
        peer_timeout: Duration,
        build_beacon: BeaconFactory,
        options: UdpDiscoveryOptions,
    ) -> Result<Self> {
        let socket = bind_discovery_socket(bind_addr)?;
        let bind_port = socket.local_addr()?.port();
        let local_interfaces = enumerate_interfaces();

        let socket_v6 = if options.ipv6 && bind_addr.is_ipv4() {
            let v6_bind = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, bind_port, 0, 0));
            match bind_discovery_socket(v6_bind) {
                Ok(s) => {
                    if let Ok(mut d) = options.diagnostics.write() {
                        d.ipv6_state = DiscoveryState::Active;
                    }
                    Some(s)
                }
                Err(e) => {
                    warn!(error = %e, "IPv6 UDP discovery socket unavailable; continuing on IPv4");
                    if let Ok(mut d) = options.diagnostics.write() {
                        d.ipv6_state = DiscoveryState::Degraded;
                    }
                    None
                }
            }
        } else {
            if let Ok(mut d) = options.diagnostics.write() {
                d.ipv6_state = if bind_addr.is_ipv6() {
                    DiscoveryState::Active
                } else {
                    DiscoveryState::Stopped
                };
            }
            None
        };

        let rate_limiter = RateLimiter::new(options.max_packets_per_sec_per_ip);
        let mut discovery = Self {
            socket,
            socket_v6,
            self_id,
            endpoints: HashMap::new(),
            broadcast_interval: interval,
            peer_timeout,
            build_beacon,
            broadcast_addr,
            bind_port,
            options,
            rate_limiter,
            local_interfaces,
            joined_v4_multicast: HashSet::new(),
            joined_v6_multicast: HashSet::new(),
        };
        discovery.sync_multicast_memberships();
        if let Ok(mut d) = discovery.options.diagnostics.write() {
            d.udp_state = DiscoveryState::Active;
            d.last_error = None;
        }
        Ok(discovery)
    }

    pub fn peers(&self) -> Vec<PeerInfo> {
        self.endpoints.values().cloned().collect()
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.socket.local_addr().context("reading discovery socket address")
    }

    fn sync_multicast_memberships(&mut self) {
        if !self.options.multicast {
            if let Ok(mut d) = self.options.diagnostics.write() {
                d.multicast_v4_state = DiscoveryState::Stopped;
            }
            return;
        }
        if self.socket.local_addr().is_ok_and(|a| a.is_ipv4()) {
            let desired_v4: Vec<(String, Ipv4Addr)> =
                multicast_v4_interfaces(&self.local_interfaces, &self.options.subnet_filter);
            let mut active_names = Vec::new();
            let mut any_ok = false;
            for (name, ip) in &desired_v4 {
                if !self.joined_v4_multicast.contains(ip) {
                    match self.socket.join_multicast_v4(self.options.multicast_v4_addr, *ip) {
                        Ok(()) => {
                            self.joined_v4_multicast.insert(*ip);
                            any_ok = true;
                            active_names.push(format!("{name} ({ip})"));
                        }
                        Err(e) => {
                            debug!(interface = %name, ip = %ip, error = %e, "IPv4 multicast join failed");
                        }
                    }
                } else {
                    any_ok = true;
                    active_names.push(format!("{name} ({ip})"));
                }
            }
            if desired_v4.is_empty()
                && !self.joined_v4_multicast.contains(&Ipv4Addr::UNSPECIFIED)
                && self
                    .socket
                    .join_multicast_v4(self.options.multicast_v4_addr, Ipv4Addr::UNSPECIFIED)
                    .is_ok()
            {
                self.joined_v4_multicast.insert(Ipv4Addr::UNSPECIFIED);
                any_ok = true;
                active_names.push("default (0.0.0.0)".to_string());
            }
            if let Ok(mut d) = self.options.diagnostics.write() {
                d.multicast_v4_state = if any_ok {
                    DiscoveryState::Active
                } else {
                    DiscoveryState::Degraded
                };
                d.active_multicast_v4_interfaces = active_names;
            }
        }

        if let Some(ref v6_sock) = self.socket_v6 {
            let desired_v6 =
                multicast_v6_interfaces(&self.local_interfaces, &self.options.subnet_filter);
            let mut active_v6_names = Vec::new();
            for (name, idx) in desired_v6 {
                if !self.joined_v6_multicast.contains(&idx) {
                    match v6_sock.join_multicast_v6(&self.options.multicast_v6_addr, idx) {
                        Ok(()) => {
                            self.joined_v6_multicast.insert(idx);
                            active_v6_names.push(format!("{name} (ifindex={idx})"));
                        }
                        Err(e) => {
                            debug!(interface = %name, idx, error = %e, "IPv6 multicast join failed");
                        }
                    }
                } else {
                    active_v6_names.push(format!("{name} (ifindex={idx})"));
                }
            }
            if let Ok(mut d) = self.options.diagnostics.write() {
                d.active_multicast_v6_interfaces = active_v6_names;
            }
        }
    }

    fn refresh_interfaces(&mut self) {
        let updated = enumerate_interfaces();
        let old_addrs: HashSet<IpAddr> = self.local_interfaces.iter().map(|i| i.addr).collect();
        let new_addrs: HashSet<IpAddr> = updated.iter().map(|i| i.addr).collect();
        if old_addrs != new_addrs {
            info!(
                previous = old_addrs.len(),
                current = new_addrs.len(),
                "local network interfaces changed; refreshing discovery targets"
            );
            self.local_interfaces = updated;
            self.sync_multicast_memberships();
            if let Ok(mut d) = self.options.diagnostics.write() {
                d.interface_refreshes = d.interface_refreshes.saturating_add(1);
            }
        } else {
            self.local_interfaces = updated;
        }
    }

    /// Run the discovery loop: send beacons and process incoming packets.
    pub async fn run(
        mut self,
        tx: tokio::sync::mpsc::UnboundedSender<DiscoveryEvent>,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut interval = tokio::time::interval(self.broadcast_interval);
        let mut buf = vec![0u8; RECV_BUFFER];
        let mut buf_v6 = vec![0u8; RECV_BUFFER];
        let mut tick_count: u64 = 0;

        loop {
            let v6_fut = async {
                match self.socket_v6.as_ref() {
                    Some(sock) => sock.recv_from(&mut buf_v6).await,
                    None => std::future::pending().await,
                }
            };

            tokio::select! {
                biased;
                result = shutdown.changed() => {
                    if result.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    tick_count = tick_count.saturating_add(1);
                    if tick_count.is_multiple_of(3) {
                        self.refresh_interfaces();
                    }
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
                        if let Some(event) = self.handle_datagram(&buf[..n], addr, DiscoverySource::UdpBroadcast) {
                            let _ = tx.send(event);
                        }
                    }
                    Err(e) => debug!(error = %e, "discovery v4 recv error"),
                },
                received_v6 = v6_fut => match received_v6 {
                    Ok((n, addr)) => {
                        if let Some(event) = self.handle_datagram(&buf_v6[..n], addr, DiscoverySource::UdpMulticast) {
                            let _ = tx.send(event);
                        }
                    }
                    Err(e) => debug!(error = %e, "discovery v6 recv error"),
                },
            }
        }
        if let Ok(mut d) = self.options.diagnostics.write() {
            d.udp_state = DiscoveryState::Stopped;
        }
    }

    async fn send_beacon(&self, beacon: &Beacon) -> Result<()> {
        let bytes = beacon.to_bytes()?;
        let mut sent_any = false;
        let mut target_labels = Vec::new();
        let mut sent_targets: HashSet<SocketAddr> = HashSet::new();

        if self.options.multi_interface {
            for (iface_name, target) in
                broadcast_targets(&self.local_interfaces, self.bind_port, &self.options.subnet_filter)
            {
                if sent_targets.insert(target) {
                    match self.socket.send_to(&bytes, target).await {
                        Ok(_) => {
                            sent_any = true;
                            target_labels.push(format!("{iface_name}->{target}"));
                        }
                        Err(e) => {
                            debug!(interface = %iface_name, %target, error = %e, "directed broadcast failed");
                        }
                    }
                }
            }
        }

        if sent_targets.insert(self.broadcast_addr) {
            match self.socket.send_to(&bytes, self.broadcast_addr).await {
                Ok(_) => {
                    sent_any = true;
                    target_labels.push(self.broadcast_addr.to_string());
                }
                Err(e) => {
                    debug!(target = %self.broadcast_addr, error = %e, "broadcast send failed");
                }
            }
        }

        if self.options.multicast && self.socket.local_addr().is_ok_and(|a| a.is_ipv4()) {
            let mcast_v4 = SocketAddr::V4(SocketAddrV4::new(
                self.options.multicast_v4_addr,
                self.bind_port,
            ));
            let v4_ifaces =
                multicast_v4_interfaces(&self.local_interfaces, &self.options.subnet_filter);
            if v4_ifaces.is_empty() {
                if sent_targets.insert(mcast_v4) {
                    match self.socket.send_to(&bytes, mcast_v4).await {
                        Ok(_) => {
                            sent_any = true;
                            target_labels.push(format!("mcast:{mcast_v4}"));
                        }
                        Err(e) => debug!(%mcast_v4, error = %e, "IPv4 multicast send failed"),
                    }
                }
            } else {
                for (iface_name, iface_ip) in v4_ifaces {
                    if let Err(e) = set_multicast_if_v4(&self.socket, iface_ip) {
                        debug!(interface = %iface_name, ip = %iface_ip, error = %e, "setting IP_MULTICAST_IF failed");
                        continue;
                    }
                    match self.socket.send_to(&bytes, mcast_v4).await {
                        Ok(_) => {
                            sent_any = true;
                            target_labels.push(format!("{iface_name}->mcast:{mcast_v4}"));
                        }
                        Err(e) => debug!(interface = %iface_name, %mcast_v4, error = %e, "IPv4 multicast send failed"),
                    }
                }
                let _ = set_multicast_if_v4(&self.socket, Ipv4Addr::UNSPECIFIED);
            }
        }

        if self.options.multicast
            && self.options.ipv6
            && let Some(ref v6_sock) = self.socket_v6
        {
            for (iface_name, idx) in
                multicast_v6_interfaces(&self.local_interfaces, &self.options.subnet_filter)
            {
                let mcast_v6 = SocketAddr::V6(SocketAddrV6::new(
                    self.options.multicast_v6_addr,
                    self.bind_port,
                    0,
                    idx,
                ));
                if sent_targets.insert(mcast_v6) {
                    match v6_sock.send_to(&bytes, mcast_v6).await {
                        Ok(_) => {
                            sent_any = true;
                            target_labels.push(format!("{iface_name}->[{mcast_v6}]"));
                        }
                        Err(e) => {
                            debug!(interface = %iface_name, %mcast_v6, error = %e, "IPv6 multicast send failed");
                        }
                    }
                }
            }
        }

        if let Ok(mut d) = self.options.diagnostics.write() {
            d.active_broadcast_targets = target_labels;
            if sent_any {
                d.packets_sent = d.packets_sent.saturating_add(1);
            }
        }
        if !sent_any {
            anyhow::bail!("no discovery transport succeeded on send");
        }
        Ok(())
    }

    pub fn handle_datagram(
        &mut self,
        payload: &[u8],
        addr: SocketAddr,
        source: DiscoverySource,
    ) -> Option<DiscoveryEvent> {
        if let Ok(mut d) = self.options.diagnostics.write() {
            d.packets_received = d.packets_received.saturating_add(1);
        }
        if payload.len() > MAX_BEACON_BYTES {
            if let Ok(mut d) = self.options.diagnostics.write() {
                d.dropped_oversized = d.dropped_oversized.saturating_add(1);
            }
            debug!(%addr, len = payload.len(), "dropping oversized discovery packet");
            return None;
        }
        if !self.options.subnet_filter.allows_ip(addr.ip()) {
            if let Ok(mut d) = self.options.diagnostics.write() {
                d.dropped_unauthorized_subnet = d.dropped_unauthorized_subnet.saturating_add(1);
            }
            debug!(%addr, "dropping discovery packet from unauthorized subnet");
            return None;
        }
        if !self.rate_limiter.allow(addr.ip()) {
            if let Ok(mut d) = self.options.diagnostics.write() {
                d.dropped_rate_limited = d.dropped_rate_limited.saturating_add(1);
            }
            debug!(%addr, "rate-limiting discovery packets from source IP");
            return None;
        }
        let beacon: Beacon = match Beacon::from_bytes(payload) {
            Ok(b) => b,
            Err(e) => {
                if let Ok(mut d) = self.options.diagnostics.write() {
                    d.dropped_malformed = d.dropped_malformed.saturating_add(1);
                }
                debug!(error = %e, %addr, "ignoring malformed beacon");
                return None;
            }
        };
        self.ingest_with_source(beacon, addr, source)
    }

    pub fn ingest(&mut self, beacon: Beacon, addr: SocketAddr) -> Option<DiscoveryEvent> {
        self.ingest_with_source(beacon, addr, DiscoverySource::UdpBroadcast)
    }

    fn ingest_with_source(
        &mut self,
        beacon: Beacon,
        addr: SocketAddr,
        source: DiscoverySource,
    ) -> Option<DiscoveryEvent> {
        // Our own broadcast/multicast can loop back to us on local interfaces.
        if beacon.node_id == self.self_id.to_hex() {
            return None;
        }
        let node_id = NodeId::try_from(beacon.node_id.as_str()).ok()?;
        if !beacon.within_bounds() {
            if let Ok(mut d) = self.options.diagnostics.write() {
                d.dropped_malformed = d.dropped_malformed.saturating_add(1);
            }
            debug!(peer = %node_id, "dropping stale, future-dated, or out-of-bounds beacon");
            return None;
        }
        if !beacon.verify() {
            if let Ok(mut d) = self.options.diagnostics.write() {
                d.dropped_invalid_sig = d.dropped_invalid_sig.saturating_add(1);
            }
            warn!(peer = %node_id, %addr, "rejecting beacon with invalid signature");
            return None;
        }
        // The address is taken from the packet, never from beacon content.
        let address = addr.ip();
        if !self.options.subnet_filter.allows_ip(address) {
            return None;
        }

        // Bound unique peers to MAX_PEERS: evict all endpoints of the stalest peer.
        let unique_peers: HashSet<NodeId> = self.endpoints.keys().map(|(id, _, _)| *id).collect();
        if !unique_peers.contains(&node_id) && unique_peers.len() >= MAX_PEERS {
            let stalest = self
                .endpoints
                .iter()
                .min_by_key(|(_, p)| p.last_seen)
                .map(|((id, _, _), _)| *id);
            if let Some(stalest_id) = stalest {
                self.endpoints.retain(|(id, _, _), _| *id != stalest_id);
            }
        }

        let key = (node_id, address, beacon.api_port);
        if !self.endpoints.contains_key(&key) {
            let peer_ep_count = self.endpoints.keys().filter(|(id, _, _)| *id == node_id).count();
            if peer_ep_count >= MAX_ENDPOINTS_PER_PEER {
                let oldest_ep = self
                    .endpoints
                    .iter()
                    .filter(|((id, _, _), _)| *id == node_id)
                    .min_by_key(|(_, p)| p.last_seen)
                    .map(|(k, _)| *k);
                if let Some(old_key) = oldest_ep {
                    self.endpoints.remove(&old_key);
                }
            }
        }

        let (iface_name, network_type) = classify_remote_ip(address, &self.local_interfaces);
        let previous = self.endpoints.get(&key).cloned();
        let changed = previous.as_ref().is_none_or(|p| {
            p.api_port != beacon.api_port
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
            source,
            interface: iface_name,
            network_type,
        };
        self.endpoints.insert(key, peer.clone());
        // Announce on first sight of this endpoint and whenever routing-relevant
        // metadata changes, preventing duplicate-event storms across interfaces.
        changed.then_some(DiscoveryEvent::PeerDiscovered(peer))
    }

    fn expire_peers(&mut self) -> Vec<DiscoveryEvent> {
        let expired_keys: Vec<(NodeId, IpAddr, u16)> = self
            .endpoints
            .iter()
            .filter(|(_, p)| p.expired(self.peer_timeout))
            .map(|(k, _)| *k)
            .collect();

        let mut lost_nodes: HashSet<NodeId> = HashSet::new();
        let mut events = Vec::new();

        for key in &expired_keys {
            self.endpoints.remove(key);
        }

        for (node_id, ip, port) in expired_keys {
            let still_has_endpoint = self.endpoints.keys().any(|(id, _, _)| *id == node_id);
            if still_has_endpoint {
                events.push(DiscoveryEvent::EndpointLost(node_id, SocketAddr::new(ip, port)));
            } else if lost_nodes.insert(node_id) {
                events.push(DiscoveryEvent::PeerLost(node_id));
            }
        }
        events
    }
}

/// Resilient supervisor around `UdpDiscovery` with bounded exponential backoff
/// (`1s -> 2s -> 4s -> 8s -> 16s -> 30s`) so socket binding failures or transient
/// interface outages recover automatically without crashing the daemon.
#[allow(clippy::too_many_arguments)]
pub async fn run_udp_supervisor(
    self_id: NodeId,
    bind_addr: SocketAddr,
    broadcast_addr: SocketAddr,
    interval: Duration,
    peer_timeout: Duration,
    build_beacon: Arc<dyn Fn() -> Option<Beacon> + Send + Sync>,
    options: UdpDiscoveryOptions,
    tx: tokio::sync::mpsc::UnboundedSender<DiscoveryEvent>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut attempt: u32 = 0;
    loop {
        if *shutdown.borrow() {
            break;
        }
        let factory_ref = Arc::clone(&build_beacon);
        let factory: BeaconFactory = Box::new(move || factory_ref());
        match UdpDiscovery::with_options(
            self_id,
            bind_addr,
            broadcast_addr,
            interval,
            peer_timeout,
            factory,
            options.clone(),
        )
        .await
        {
            Ok(discovery) => {
                attempt = 0;
                discovery.run(tx.clone(), shutdown.clone()).await;
                if *shutdown.borrow() {
                    break;
                }
                warn!("UDP discovery loop exited unexpectedly; restarting");
            }
            Err(e) => {
                attempt = attempt.saturating_add(1);
                let backoff_secs = (1u64 << attempt.min(5)).min(30);
                if let Ok(mut d) = options.diagnostics.write() {
                    d.udp_state = DiscoveryState::Recovering;
                    d.recovery_restarts = d.recovery_restarts.saturating_add(1);
                    d.last_error = Some(e.to_string());
                }
                warn!(error = %e, retry_secs = backoff_secs, "UDP discovery bind failed; retrying");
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
    if let Ok(mut d) = options.diagnostics.write() {
        d.udp_state = DiscoveryState::Stopped;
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
            if bind_addr.is_ipv6() {
                // Keep IPv6 socket strictly V6 so binding both 0.0.0.0 and [::] on the same port succeeds.
                libc::setsockopt(
                    fd,
                    libc::IPPROTO_IPV6,
                    libc::IPV6_V6ONLY,
                    &yes as *const libc::c_int as *const libc::c_void,
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                );
                let hops: libc::c_int = 1;
                libc::setsockopt(
                    fd,
                    libc::IPPROTO_IPV6,
                    libc::IPV6_MULTICAST_HOPS,
                    &hops as *const libc::c_int as *const libc::c_void,
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                );
            } else {
                let ttl: libc::c_uchar = 1;
                libc::setsockopt(
                    fd,
                    libc::IPPROTO_IP,
                    libc::IP_MULTICAST_TTL,
                    &ttl as *const libc::c_uchar as *const libc::c_void,
                    std::mem::size_of::<libc::c_uchar>() as libc::socklen_t,
                );
            }
        }
        if let Err(error) = bind_fd(fd, bind_addr) {
            unsafe { libc::close(fd) };
            anyhow::bail!("binding UDP discovery socket to {bind_addr}: {error}");
        }
        let socket = unsafe { std::net::UdpSocket::from_raw_fd(fd) };
        if bind_addr.is_ipv4() {
            socket.set_broadcast(true).context("enabling broadcast on UDP socket")?;
        }
        socket.set_nonblocking(true).context("setting discovery socket nonblocking")?;
        tokio::net::UdpSocket::from_std(socket).context("converting discovery socket")
    }
    #[cfg(not(unix))]
    {
        let socket = std::net::UdpSocket::bind(bind_addr)
            .with_context(|| format!("binding UDP discovery socket to {bind_addr}"))?;
        if bind_addr.is_ipv4() {
            socket.set_broadcast(true).context("enabling broadcast on UDP socket")?;
        }
        socket.set_nonblocking(true).context("setting discovery socket nonblocking")?;
        tokio::net::UdpSocket::from_std(socket).context("converting discovery socket")
    }
}

#[cfg(unix)]
fn bind_fd(fd: libc::c_int, addr: SocketAddr) -> std::io::Result<()> {
    let result = match addr {
        SocketAddr::V4(addr) => {
            let storage = libc::sockaddr_in {
                #[cfg(any(
                    target_os = "macos",
                    target_os = "ios",
                    target_os = "freebsd",
                    target_os = "openbsd",
                    target_os = "netbsd"
                ))]
                sin_len: std::mem::size_of::<libc::sockaddr_in>() as u8,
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
                #[cfg(any(
                    target_os = "macos",
                    target_os = "ios",
                    target_os = "freebsd",
                    target_os = "openbsd",
                    target_os = "netbsd"
                ))]
                sin6_len: std::mem::size_of::<libc::sockaddr_in6>() as u8,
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

fn set_multicast_if_v4(sock: &tokio::net::UdpSocket, iface_ip: Ipv4Addr) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let addr = libc::in_addr {
            s_addr: u32::from(iface_ip).to_be(),
        };
        let rc = unsafe {
            libc::setsockopt(
                sock.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_MULTICAST_IF,
                &addr as *const libc::in_addr as *const libc::c_void,
                std::mem::size_of::<libc::in_addr>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (sock, iface_ip);
        Ok(())
    }
}

/// Build and sign a beacon describing this node.
#[allow(clippy::too_many_arguments)]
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

/// A beacon is a peer only when its signature, freshness, and bounds check out.
/// The address is the one the packet or connection was observed on, never a field
/// inside the beacon.
pub fn peer_from_verified_beacon(beacon: &Beacon, observed: IpAddr) -> Option<PeerInfo> {
    if observed.is_unspecified() || observed.is_multicast() {
        return None;
    }
    if !beacon.within_bounds() || !beacon.verify() {
        return None;
    }
    let node_id = NodeId::try_from(beacon.node_id.as_str()).ok()?;
    let local_ifaces = enumerate_interfaces();
    let (interface, network_type) = classify_remote_ip(observed, &local_ifaces);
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
        source: DiscoverySource::UdpBroadcast,
        interface,
        network_type,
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
    fn stale_or_oversized_beacon_is_rejected() {
        let ident = NodeIdentity::generate("alpha".into()).unwrap();
        let mut stale = signed_beacon(&ident, "10.0.0.5:9100");
        stale.timestamp -= 600;
        stale.sign(&ident.signing_key().unwrap()).unwrap();
        assert!(peer_from_verified_beacon(&stale, "10.0.0.5".parse().unwrap()).is_none());

        let mut huge_name = signed_beacon(&ident, "10.0.0.5:9100");
        huge_name.name = "x".repeat(MAX_BEACON_NAME_LEN + 10);
        huge_name.sign(&ident.signing_key().unwrap()).unwrap();
        assert!(peer_from_verified_beacon(&huge_name, "10.0.0.5".parse().unwrap()).is_none());

        let oversized = vec![b'a'; MAX_BEACON_BYTES + 10];
        assert!(Beacon::from_bytes(&oversized).is_err());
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
            source: DiscoverySource::UdpBroadcast,
            interface: None,
            network_type: NetworkType::Unknown,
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
