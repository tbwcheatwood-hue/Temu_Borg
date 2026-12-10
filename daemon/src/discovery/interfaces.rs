//! Network interface enumeration, adapter classification, subnet filtering,
//! IPv4/IPv6 formatting, and read-only ARP neighbor awareness.
//!
//! Uses `libc::getifaddrs` on Unix with an RAII drop guard so native interface
//! pointers are always freed. Never invents speeds or addresses.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};

/// Classification of a local or peer network adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkType {
    Ethernet,
    Wifi,
    Loopback,
    Virtual,
    RoutedLan,
    #[default]
    Unknown,
}

impl std::fmt::Display for NetworkType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            NetworkType::Ethernet => "ethernet",
            NetworkType::Wifi => "wifi",
            NetworkType::Loopback => "loopback",
            NetworkType::Virtual => "virtual",
            NetworkType::RoutedLan => "routed_lan",
            NetworkType::Unknown => "unknown",
        })
    }
}

/// Snapshot of a local network interface address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalInterface {
    pub name: String,
    pub index: u32,
    pub addr: IpAddr,
    pub prefix_len: u8,
    pub broadcast: Option<Ipv4Addr>,
    pub network_type: NetworkType,
    pub is_up: bool,
    pub is_running: bool,
    pub is_loopback: bool,
    pub supports_broadcast: bool,
    pub supports_multicast: bool,
    pub speed_mbps: Option<u64>,
}

/// Parsed IPv4 or IPv6 CIDR block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cidr {
    V4 { network: u32, prefix: u8 },
    V6 { network: u128, prefix: u8 },
}

impl Cidr {
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self, ip) {
            (Cidr::V4 { network, prefix }, IpAddr::V4(v4)) => {
                if *prefix == 0 {
                    return true;
                }
                let mask = u32::MAX.checked_shl(32 - u32::from(*prefix)).unwrap_or(0);
                (u32::from(v4) & mask) == *network
            }
            (Cidr::V6 { network, prefix }, IpAddr::V6(v6)) => {
                if *prefix == 0 {
                    return true;
                }
                let mask = u128::MAX.checked_shl(128 - u32::from(*prefix)).unwrap_or(0);
                (u128::from(v6) & mask) == *network
            }
            _ => false,
        }
    }

    pub fn prefix_len(&self) -> u8 {
        match self {
            Cidr::V4 { prefix, .. } | Cidr::V6 { prefix, .. } => *prefix,
        }
    }
}

/// Parse an IPv4 or IPv6 CIDR string like `192.168.1.0/24` or `fd00::/8`.
pub fn parse_cidr(value: &str) -> Result<Cidr> {
    let trimmed = value.trim();
    let (ip_str, prefix_str) = trimmed
        .split_once('/')
        .with_context(|| format!("expected CIDR '<ip>/<prefix>', got '{trimmed}'"))?;
    let ip: IpAddr = ip_str
        .trim()
        .parse()
        .with_context(|| format!("invalid IP in CIDR '{trimmed}'"))?;
    let prefix: u8 = prefix_str
        .trim()
        .parse()
        .with_context(|| format!("invalid prefix length in CIDR '{trimmed}'"))?;
    match ip {
        IpAddr::V4(v4) => {
            if prefix > 32 {
                anyhow::bail!("IPv4 CIDR prefix {prefix} > 32 in '{trimmed}'");
            }
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0)
            };
            Ok(Cidr::V4 {
                network: u32::from(v4) & mask,
                prefix,
            })
        }
        IpAddr::V6(v6) => {
            if prefix > 128 {
                anyhow::bail!("IPv6 CIDR prefix {prefix} > 128 in '{trimmed}'");
            }
            let mask = if prefix == 0 {
                0
            } else {
                u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0)
            };
            Ok(Cidr::V6 {
                network: u128::from(v6) & mask,
                prefix,
            })
        }
    }
}

/// Enforces interface and subnet allow-lists and blocks unintended public/tunnel origins.
#[derive(Debug, Clone, Default)]
pub struct SubnetFilter {
    allowed_interfaces: Vec<String>,
    allowed_subnets: Vec<Cidr>,
    allow_non_private: bool,
}

impl SubnetFilter {
    pub fn new(
        allowed_interfaces: Vec<String>,
        allowed_subnets: &[String],
        allow_non_private: bool,
    ) -> Result<Self> {
        let mut parsed = Vec::with_capacity(allowed_subnets.len());
        for cidr in allowed_subnets {
            let trimmed = cidr.trim();
            if !trimmed.is_empty() {
                parsed.push(parse_cidr(trimmed)?);
            }
        }
        let cleaned_ifaces = allowed_interfaces
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Ok(Self {
            allowed_interfaces: cleaned_ifaces,
            allowed_subnets: parsed,
            allow_non_private,
        })
    }

    pub fn from_config(cfg: &crate::config::DiscoveryConfig) -> Result<Self> {
        Self::new(
            cfg.allowed_interfaces.clone(),
            &cfg.allowed_subnets,
            cfg.allow_non_private,
        )
    }

    pub fn allows_interface(&self, name: &str) -> bool {
        self.allowed_interfaces.is_empty()
            || self.allowed_interfaces.iter().any(|allowed| allowed == name)
    }

    pub fn allows_ip(&self, ip: IpAddr) -> bool {
        if ip.is_unspecified() || ip.is_multicast() {
            return false;
        }
        if !self.allowed_subnets.is_empty() {
            return ip.is_loopback() || self.allowed_subnets.iter().any(|cidr| cidr.contains(ip));
        }
        if self.allow_non_private {
            return true;
        }
        is_local_or_private_ip(ip)
    }
}

/// True for Tailscale CGNAT addresses (`100.64.0.0/10`).
pub fn is_tailscale_cgnat(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}

/// True for any `IpAddr` inside Tailscale's CGNAT range (`100.64.0.0/10`).
pub fn is_tailscale_ip(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v4) if is_tailscale_cgnat(v4))
}

/// Reachable IPv4 addresses of this host, grouped into LAN and Tailscale ranges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalReachableAddresses {
    pub lan_ips: Vec<String>,
    pub tailscale_ips: Vec<String>,
}

fn is_ignored_virtual_iface(iface: &LocalInterface) -> bool {
    if iface.network_type == NetworkType::Virtual {
        return true;
    }
    let lower = iface.name.to_ascii_lowercase();
    lower.starts_with("docker")
        || lower.starts_with("br-")
        || lower.starts_with("veth")
        || lower.starts_with("virbr")
        || lower.starts_with("cni")
        || lower.starts_with("flannel")
        || lower.starts_with("kube")
        || lower.starts_with("podman")
}

/// Classify active non-loopback IPv4 interfaces into reachable LAN and Tailscale IPs.
pub fn classify_reachable_interfaces(ifaces: &[LocalInterface]) -> LocalReachableAddresses {
    let mut lan_ips = Vec::new();
    let mut tailscale_ips = Vec::new();
    let mut lan_candidates: Vec<&LocalInterface> = Vec::new();

    for iface in ifaces {
        if !iface.is_up || iface.is_loopback {
            continue;
        }
        let IpAddr::V4(v4) = iface.addr else {
            continue;
        };
        if v4.is_unspecified() || v4.is_link_local() {
            continue;
        }
        let ip_str = v4.to_string();
        if is_tailscale_cgnat(v4) || iface.name.to_ascii_lowercase().starts_with("tailscale") {
            if !tailscale_ips.contains(&ip_str) {
                tailscale_ips.push(ip_str);
            }
            continue;
        }
        if is_ignored_virtual_iface(iface) {
            continue;
        }
        lan_candidates.push(iface);
    }

    // Put Ethernet and Wi-Fi before other non-virtual interfaces.
    lan_candidates.sort_by_key(|iface| match iface.network_type {
        NetworkType::Ethernet => 0u8,
        NetworkType::Wifi => 1u8,
        _ => 2u8,
    });
    for iface in lan_candidates {
        let ip_str = iface.addr.to_string();
        if !lan_ips.contains(&ip_str) {
            lan_ips.push(ip_str);
        }
    }

    LocalReachableAddresses { lan_ips, tailscale_ips }
}

/// Enumerate active interfaces on this host and return its reachable LAN & Tailscale IPv4 addresses.
pub fn local_reachable_addresses() -> LocalReachableAddresses {
    classify_reachable_interfaces(&enumerate_interfaces())
}

/// True for loopback, RFC1918/link-local/Tailscale CGNAT IPv4, and ULA/link-local IPv6 (excluding tunnels).
pub fn is_local_or_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private() || v4.is_link_local() || v4.is_loopback() || is_tailscale_cgnat(v4)
        }
        IpAddr::V6(v6) => {
            if is_v6_tunnel_or_mapped(v6) {
                return v6.to_ipv4_mapped().is_some_and(|v4| is_local_or_private_ip(IpAddr::V4(v4)));
            }
            v6.is_loopback() || is_v6_unique_local(v6) || is_v6_link_local(v6)
        }
    }
}

fn is_v6_tunnel_or_mapped(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    let teredo = seg[0] == 0x2001 && seg[1] == 0;
    let six_to_four = seg[0] == 0x2002;
    teredo || six_to_four || ip.to_ipv4_mapped().is_some()
}

fn is_v6_unique_local(ip: Ipv6Addr) -> bool {
    ip.segments()[0] & 0xfe00 == 0xfc00
}

fn is_v6_link_local(ip: Ipv6Addr) -> bool {
    ip.segments()[0] & 0xffc0 == 0xfe80
}

/// Format an HTTP origin cleanly for both IPv4 and IPv6 addresses.
pub fn format_http_origin(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("http://{v4}:{port}"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
    }
}

/// Compute directed IPv4 broadcast targets from active local interfaces.
pub fn broadcast_targets(
    interfaces: &[LocalInterface],
    port: u16,
    filter: &SubnetFilter,
) -> Vec<(String, SocketAddr)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for iface in interfaces {
        if !iface.is_up
            || !iface.is_running
            || iface.is_loopback
            || !iface.supports_broadcast
            || iface.network_type == NetworkType::Virtual
            || !filter.allows_interface(&iface.name)
        {
            continue;
        }
        let Some(bcast) = iface.broadcast else {
            continue;
        };
        if bcast.is_unspecified() {
            continue;
        }
        // Validate the interface's own IP is permitted by the subnet filter.
        if !filter.allows_ip(iface.addr) {
            continue;
        }
        let target = SocketAddr::V4(SocketAddrV4::new(bcast, port));
        if seen.insert(target) {
            out.push((iface.name.clone(), target));
        }
    }
    out
}

/// Return eligible IPv4 interfaces for multicast join/send.
pub fn multicast_v4_interfaces(
    interfaces: &[LocalInterface],
    filter: &SubnetFilter,
) -> Vec<(String, Ipv4Addr)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for iface in interfaces {
        if !iface.is_up
            || !iface.is_running
            || iface.is_loopback
            || !iface.supports_multicast
            || iface.network_type == NetworkType::Virtual
            || !filter.allows_interface(&iface.name)
        {
            continue;
        }
        if let IpAddr::V4(v4) = iface.addr
            && filter.allows_ip(iface.addr)
            && seen.insert(v4)
        {
            out.push((iface.name.clone(), v4));
        }
    }
    out
}

/// Return eligible IPv6 interface indices for multicast join/send.
pub fn multicast_v6_interfaces(
    interfaces: &[LocalInterface],
    filter: &SubnetFilter,
) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for iface in interfaces {
        if !iface.is_up
            || !iface.is_running
            || iface.is_loopback
            || !iface.supports_multicast
            || iface.network_type == NetworkType::Virtual
            || iface.index == 0
            || !filter.allows_interface(&iface.name)
        {
            continue;
        }
        if matches!(iface.addr, IpAddr::V6(_))
            && filter.allows_ip(iface.addr)
            && seen.insert(iface.index)
        {
            out.push((iface.name.clone(), iface.index));
        }
    }
    out
}

/// Classify a remote peer IP by matching against local interface subnets (longest prefix wins).
pub fn classify_remote_ip(
    remote: IpAddr,
    local_interfaces: &[LocalInterface],
) -> (Option<String>, NetworkType) {
    if remote.is_loopback() {
        return (Some("lo".to_string()), NetworkType::Loopback);
    }
    let mut best: Option<(&LocalInterface, u8)> = None;
    for iface in local_interfaces {
        if iface.is_loopback {
            continue;
        }
        let matched = match (iface.addr, remote) {
            (IpAddr::V4(local), IpAddr::V4(rem)) => {
                let prefix = iface.prefix_len;
                let mask = if prefix == 0 {
                    0
                } else {
                    u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0)
                };
                (u32::from(local) & mask) == (u32::from(rem) & mask)
            }
            (IpAddr::V6(local), IpAddr::V6(rem)) => {
                let prefix = iface.prefix_len;
                let mask = if prefix == 0 {
                    0
                } else {
                    u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0)
                };
                (u128::from(local) & mask) == (u128::from(rem) & mask)
            }
            _ => false,
        };
        if matched {
            let prefer = match best {
                None => true,
                Some((_, prev_prefix)) => iface.prefix_len > prev_prefix,
            };
            if prefer {
                best = Some((iface, iface.prefix_len));
            }
        }
    }
    if let Some((iface, _)) = best {
        return (Some(iface.name.clone()), iface.network_type);
    }
    if is_local_or_private_ip(remote) {
        (None, NetworkType::RoutedLan)
    } else {
        (None, NetworkType::Unknown)
    }
}

/// Read-only ARP table entry for local diagnostics. Never implies authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArpNeighbor {
    pub ip: IpAddr,
    pub hw_address: String,
    pub interface: String,
}

/// Read local ARP cache entries (Linux `/proc/net/arp`) filtered by `SubnetFilter`.
pub fn read_arp_neighbors(filter: &SubnetFilter) -> Vec<ArpNeighbor> {
    #[cfg(target_os = "linux")]
    {
        let Ok(content) = std::fs::read_to_string("/proc/net/arp") else {
            return Vec::new();
        };
        parse_proc_net_arp(&content, filter)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = filter;
        Vec::new()
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_proc_net_arp(content: &str, filter: &SubnetFilter) -> Vec<ArpNeighbor> {
    let mut out = Vec::new();
    for line in content.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 6 {
            continue;
        }
        let Ok(ip) = cols[0].parse::<IpAddr>() else {
            continue;
        };
        let flags = cols[2];
        let mac = cols[3];
        let iface = cols[5];
        if flags == "0x0" || mac == "00:00:00:00:00:00" {
            continue;
        }
        if !filter.allows_interface(iface) || !filter.allows_ip(ip) {
            continue;
        }
        out.push(ArpNeighbor {
            ip,
            hw_address: mac.to_string(),
            interface: iface.to_string(),
        });
    }
    out
}

/// Enumerate active/configured local network interfaces and their addresses.
pub fn enumerate_interfaces() -> Vec<LocalInterface> {
    #[cfg(unix)]
    {
        enumerate_unix_interfaces()
    }
    #[cfg(not(unix))]
    {
        Vec::new()
    }
}

#[cfg(unix)]
fn enumerate_unix_interfaces() -> Vec<LocalInterface> {
    struct IfAddrsGuard(*mut libc::ifaddrs);
    impl Drop for IfAddrsGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
    }

    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    let rc = unsafe { libc::getifaddrs(&mut head) };
    if rc != 0 || head.is_null() {
        return Vec::new();
    }
    let _guard = IfAddrsGuard(head);

    let mut out = Vec::new();
    let mut cur = head;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() {
            continue;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
            .to_string_lossy()
            .into_owned();
        let flags = ifa.ifa_flags as libc::c_int;
        let is_up = (flags & libc::IFF_UP) != 0;
        let is_running = (flags & libc::IFF_RUNNING) != 0;
        let is_loopback = (flags & libc::IFF_LOOPBACK) != 0;
        let supports_broadcast = (flags & libc::IFF_BROADCAST) != 0;
        let supports_multicast = (flags & libc::IFF_MULTICAST) != 0;
        let index = unsafe { libc::if_nametoindex(ifa.ifa_name) };

        let sa_family = unsafe { (*ifa.ifa_addr).sa_family as libc::c_int };
        if sa_family == libc::AF_INET {
            let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            let prefix_len = if !ifa.ifa_netmask.is_null()
                && unsafe { (*ifa.ifa_netmask).sa_family as libc::c_int } == libc::AF_INET
            {
                let mask = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in) };
                u32::from_be(mask.sin_addr.s_addr).leading_ones() as u8
            } else {
                24
            };
            #[cfg(any(
                target_os = "macos",
                target_os = "ios",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd"
            ))]
            let broadcast_addr = ifa.ifa_dstaddr;
            #[cfg(not(any(
                target_os = "macos",
                target_os = "ios",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd"
            )))]
            let broadcast_addr = ifa.ifa_ifu;

            let broadcast = if !supports_broadcast || is_loopback || prefix_len >= 31 {
                None
            } else if !broadcast_addr.is_null()
                && unsafe { (*broadcast_addr).sa_family as libc::c_int } == libc::AF_INET
            {
                let bsa = unsafe { &*(broadcast_addr as *const libc::sockaddr_in) };
                Some(Ipv4Addr::from(u32::from_be(bsa.sin_addr.s_addr)))
            } else {
                let mask = if prefix_len == 0 {
                    0
                } else {
                    u32::MAX.checked_shl(32 - u32::from(prefix_len)).unwrap_or(0)
                };
                Some(Ipv4Addr::from((u32::from(ip) & mask) | !mask))
            };
            let (network_type, speed_mbps) = classify_interface(&name, is_loopback);
            out.push(LocalInterface {
                name,
                index,
                addr: IpAddr::V4(ip),
                prefix_len,
                broadcast,
                network_type,
                is_up,
                is_running,
                is_loopback,
                supports_broadcast,
                supports_multicast,
                speed_mbps,
            });
        } else if sa_family == libc::AF_INET6 {
            let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
            let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            let prefix_len = if !ifa.ifa_netmask.is_null()
                && unsafe { (*ifa.ifa_netmask).sa_family as libc::c_int } == libc::AF_INET6
            {
                let mask6 = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in6) };
                u128::from_be_bytes(mask6.sin6_addr.s6_addr).leading_ones() as u8
            } else {
                64
            };
            let (network_type, speed_mbps) = classify_interface(&name, is_loopback);
            out.push(LocalInterface {
                name,
                index,
                addr: IpAddr::V6(ip),
                prefix_len,
                broadcast: None,
                network_type,
                is_up,
                is_running,
                is_loopback,
                supports_broadcast: false,
                supports_multicast,
                speed_mbps,
            });
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn classify_interface(name: &str, is_loopback: bool) -> (NetworkType, Option<u64>) {
    if is_loopback || name == "lo" {
        return (NetworkType::Loopback, None);
    }
    let sys_base = std::path::Path::new("/sys/class/net").join(name);
    let speed = std::fs::read_to_string(sys_base.join("speed"))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|&v| v > 0)
        .map(|v| v as u64);

    if sys_base.join("wireless").exists() || sys_base.join("phy80211").exists() {
        return (NetworkType::Wifi, speed);
    }
    let is_virtual_sysfs = std::fs::canonicalize(&sys_base)
        .map(|p| p.to_string_lossy().contains("/devices/virtual/net/"))
        .unwrap_or(false);
    if is_virtual_sysfs || looks_virtual_iface(name) {
        return (NetworkType::Virtual, speed);
    }
    if std::fs::read_to_string(sys_base.join("type"))
        .ok()
        .is_some_and(|t| t.trim() == "1")
    {
        return (NetworkType::Ethernet, speed);
    }
    (classify_by_name(name), speed)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn classify_interface(name: &str, is_loopback: bool) -> (NetworkType, Option<u64>) {
    if is_loopback || name.starts_with("lo") {
        return (NetworkType::Loopback, None);
    }
    (classify_by_name(name), None)
}

#[cfg(unix)]
fn looks_virtual_iface(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with("docker")
        || n.starts_with("veth")
        || n.starts_with("br-")
        || n.starts_with("virbr")
        || n.starts_with("tun")
        || n.starts_with("tap")
        || n.starts_with("utun")
        || n.starts_with("wg")
        || n.starts_with("tailscale")
        || n.starts_with("zt")
        || n.starts_with("vmnet")
        || n.starts_with("vboxnet")
}

#[cfg(unix)]
fn classify_by_name(name: &str) -> NetworkType {
    if looks_virtual_iface(name) {
        return NetworkType::Virtual;
    }
    let n = name.to_ascii_lowercase();
    if n.starts_with("wl") || n.starts_with("wifi") {
        return NetworkType::Wifi;
    }
    if n.starts_with("eth") || n.starts_with("en") {
        return NetworkType::Ethernet;
    }
    NetworkType::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(
        name: &str,
        addr: &str,
        prefix_len: u8,
        broadcast: Option<&str>,
        network_type: NetworkType,
    ) -> LocalInterface {
        LocalInterface {
            name: name.into(),
            index: 2,
            addr: addr.parse().unwrap(),
            prefix_len,
            broadcast: broadcast.map(|b| b.parse().unwrap()),
            network_type,
            is_up: true,
            is_running: true,
            is_loopback: network_type == NetworkType::Loopback,
            supports_broadcast: broadcast.is_some(),
            supports_multicast: true,
            speed_mbps: None,
        }
    }

    #[test]
    fn cidr_parsing_and_matching_v4_and_v6() {
        let v4 = parse_cidr("192.168.10.5/24").unwrap();
        assert!(v4.contains("192.168.10.99".parse().unwrap()));
        assert!(!v4.contains("192.168.11.1".parse().unwrap()));
        assert!(!v4.contains("fd00::1".parse().unwrap()));

        let v6 = parse_cidr("fd12:3456:789a::1/48").unwrap();
        assert!(v6.contains("fd12:3456:789a:0001::42".parse().unwrap()));
        assert!(!v6.contains("fd12:3456:789b::1".parse().unwrap()));

        assert!(parse_cidr("10.0.0.1/33").is_err());
        assert!(parse_cidr("fd00::1/129").is_err());
        assert!(parse_cidr("not-a-cidr").is_err());
    }

    #[test]
    fn subnet_filter_blocks_public_tunnels_and_unspecified() {
        let filter = SubnetFilter::new(vec![], &[], false).unwrap();
        assert!(filter.allows_ip("192.168.1.50".parse().unwrap()));
        assert!(filter.allows_ip("10.0.0.2".parse().unwrap()));
        assert!(filter.allows_ip("169.254.1.5".parse().unwrap()));
        assert!(filter.allows_ip("127.0.0.1".parse().unwrap()));
        assert!(filter.allows_ip("100.64.0.1".parse().unwrap()));
        assert!(filter.allows_ip("100.127.255.254".parse().unwrap()));
        assert!(filter.allows_ip("fe80::1".parse().unwrap()));
        assert!(filter.allows_ip("fd00::1".parse().unwrap()));
        assert!(filter.allows_ip("::1".parse().unwrap()));

        assert!(!filter.allows_ip("100.63.255.255".parse().unwrap()));
        assert!(!filter.allows_ip("100.128.0.0".parse().unwrap()));
        assert!(!filter.allows_ip("0.0.0.0".parse().unwrap()));
        assert!(!filter.allows_ip("::".parse().unwrap()));
        assert!(!filter.allows_ip("224.0.0.1".parse().unwrap()));
        assert!(!filter.allows_ip("8.8.8.8".parse().unwrap()));
        assert!(!filter.allows_ip("2001:0:5ef5:79fd::1".parse().unwrap()));
        assert!(!filter.allows_ip("2002:c000:0204::1".parse().unwrap()));

        let restricted = SubnetFilter::new(vec!["eth0".into()], &["10.20.0.0/16".into()], false).unwrap();
        assert!(restricted.allows_interface("eth0"));
        assert!(!restricted.allows_interface("wlan0"));
        assert!(restricted.allows_ip("10.20.30.40".parse().unwrap()));
        assert!(!restricted.allows_ip("192.168.1.10".parse().unwrap()));
    }

    #[test]
    fn broadcast_targets_dedup_and_skip_virtual_and_loopback() {
        let ifaces = vec![
            iface("lo", "127.0.0.1", 8, None, NetworkType::Loopback),
            iface("docker0", "172.17.0.1", 16, Some("172.17.255.255"), NetworkType::Virtual),
            iface("eth0", "192.168.1.10", 24, Some("192.168.1.255"), NetworkType::Ethernet),
            iface("wlan0", "192.168.1.11", 24, Some("192.168.1.255"), NetworkType::Wifi),
            iface("wlan1", "10.0.0.5", 24, Some("10.0.0.255"), NetworkType::Wifi),
        ];
        let filter = SubnetFilter::default();
        let targets = broadcast_targets(&ifaces, 9101, &filter);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].1, "192.168.1.255:9101".parse().unwrap());
        assert_eq!(targets[1].1, "10.0.0.255:9101".parse().unwrap());
    }

    #[test]
    fn classify_remote_ip_prefers_longest_prefix_match() {
        let ifaces = vec![
            iface("eth0", "10.0.0.2", 16, Some("10.0.255.255"), NetworkType::Ethernet),
            iface("wlan0", "10.0.5.2", 24, Some("10.0.5.255"), NetworkType::Wifi),
        ];
        let (name, kind) = classify_remote_ip("10.0.5.42".parse().unwrap(), &ifaces);
        assert_eq!(name.as_deref(), Some("wlan0"));
        assert_eq!(kind, NetworkType::Wifi);

        let (name2, kind2) = classify_remote_ip("10.0.9.42".parse().unwrap(), &ifaces);
        assert_eq!(name2.as_deref(), Some("eth0"));
        assert_eq!(kind2, NetworkType::Ethernet);

        let (name3, kind3) = classify_remote_ip("172.16.4.4".parse().unwrap(), &ifaces);
        assert!(name3.is_none());
        assert_eq!(kind3, NetworkType::RoutedLan);
    }

    #[test]
    fn format_http_origin_brackets_ipv6() {
        assert_eq!(format_http_origin("10.0.0.5".parse().unwrap(), 8080), "http://10.0.0.5:8080");
        assert_eq!(format_http_origin("::1".parse().unwrap(), 8080), "http://[::1]:8080");
        assert_eq!(
            format_http_origin("fe80::1".parse().unwrap(), 1234),
            "http://[fe80::1]:1234"
        );
    }

    #[test]
    fn arp_parser_ignores_incomplete_and_unauthorized_entries() {
        let sample = "\
IP address       HW type     Flags       HW address            Mask     Device
192.168.1.50     0x1         0x2         aa:bb:cc:dd:ee:ff     *        eth0
192.168.1.51     0x1         0x0         00:00:00:00:00:00     *        eth0
8.8.8.8          0x1         0x2         11:22:33:44:55:66     *        eth0
";
        let filter = SubnetFilter::default();
        let entries = parse_proc_net_arp(sample, &filter);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].ip, "192.168.1.50".parse::<IpAddr>().unwrap());
        assert_eq!(entries[0].interface, "eth0");
    }

    #[test]
    fn enumerate_interfaces_runs_without_panicking() {
        let ifaces = enumerate_interfaces();
        // On Unix systems in CI/containers there should at least be loopback.
        #[cfg(unix)]
        assert!(!ifaces.is_empty());
    }

    #[test]
    fn classify_reachable_interfaces_separates_lan_and_tailscale() {
        let ifaces = vec![
            iface("lo", "127.0.0.1", 8, None, NetworkType::Loopback),
            iface("docker0", "172.17.0.1", 16, Some("172.17.255.255"), NetworkType::Virtual),
            iface("eth0", "169.254.10.5", 16, None, NetworkType::Ethernet),
            iface("wlan0", "192.168.1.42", 24, Some("192.168.1.255"), NetworkType::Wifi),
            iface("eth1", "10.0.0.15", 24, Some("10.0.0.255"), NetworkType::Ethernet),
            iface("tailscale0", "100.88.12.34", 32, None, NetworkType::Unknown),
        ];
        let classified = classify_reachable_interfaces(&ifaces);
        assert_eq!(classified.lan_ips, vec!["10.0.0.15", "192.168.1.42"]);
        assert_eq!(classified.tailscale_ips, vec!["100.88.12.34"]);
    }
}
