//! Network discovery: UDP beacons, multicast, mDNS, interface enumeration, and manual peers.

pub mod beacon;
pub mod interfaces;
pub mod mdns;
pub mod tailscale;

pub use beacon::{
    build_own_beacon, peer_from_verified_beacon, Beacon, BeaconFactory, DiscoveryDiagnostics,
    DiscoveryEvent, DiscoveryState, PeerInfo, UdpDiscovery,
};
pub use interfaces::{
    broadcast_targets, classify_reachable_interfaces, classify_remote_ip, enumerate_interfaces,
    format_http_origin, is_tailscale_ip, local_reachable_addresses, multicast_v4_interfaces,
    multicast_v6_interfaces, parse_cidr, read_arp_neighbors, ArpNeighbor, Cidr, LocalInterface,
    LocalReachableAddresses, NetworkType, SubnetFilter,
};
pub use mdns::{peer_from_txt, SERVICE_TYPE};
pub use tailscale::{
    parse_tailscale_status, run_tailscale_supervisor, TailscaleCandidate, TailscaleDiscoveryConfig,
};
