//! Network discovery: UDP beacons, optional mDNS, and manual peers.

pub mod beacon;
pub mod mdns;

pub use beacon::{
    peer_from_verified_beacon, Beacon, BeaconFactory, DiscoveryEvent, PeerInfo, UdpDiscovery, build_own_beacon,
};
pub use mdns::{peer_from_txt, SERVICE_TYPE};
