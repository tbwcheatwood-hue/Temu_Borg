//! Link probing, quality scoring, and multi-path route selection.

pub mod multipath;
pub mod probe;
pub mod quality;
pub mod traits;

pub use multipath::{
    score_endpoint, select_best_route, DiscoverySource, EndpointTrust, PeerEndpoint,
    RouteSelection, RouteSelectionPolicy,
};
pub use probe::TcpLinkProber;
pub use quality::{EndpointQualityTracker, LinkMetrics, LinkQualityTier, RoutePreference};
pub use traits::{LinkClass, LinkProbe, LinkProbeResult};
