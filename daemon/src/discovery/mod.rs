//! Network discovery module: UDP beacon (primary) + mDNS stub (planned).

pub mod beacon;
pub mod mdns;

pub use beacon::{DiscoveryEvent, PeerInfo, UdpDiscovery, build_own_beacon, BeaconFactory};
pub use mdns::MdnsDiscovery;
