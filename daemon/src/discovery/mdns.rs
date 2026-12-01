//! mDNS discovery stub.
//!
//! mDNS-based peer discovery is planned but not yet implemented. This stub
//! keeps the discovery interface honest: it reports no peers and never
//! fabricates mDNS results.

use crate::discovery::beacon::PeerInfo;

/// Placeholder mDNS discovery. Returns no peers.
pub struct MdnsDiscovery;

impl MdnsDiscovery {
    pub async fn new() -> anyhow::Result<Self> {
        Ok(Self)
    }

    /// No peers discovered via mDNS in this release.
    pub async fn peers(&self) -> anyhow::Result<Vec<PeerInfo>> {
        Ok(Vec::new())
    }
}

impl Default for MdnsDiscovery {
    fn default() -> Self {
        Self
    }
}
