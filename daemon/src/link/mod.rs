//! Link probing module: latency + bandwidth classification (Part 2 implementation).

pub mod probe;
pub mod traits;

pub use probe::TcpLinkProber;
pub use traits::{LinkClass, LinkProbe, LinkProbeResult};
