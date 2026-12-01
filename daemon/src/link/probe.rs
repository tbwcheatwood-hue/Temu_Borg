//! Link prober: measures latency and bandwidth to a peer during handshake.
//!
//! Runs a TCP round-trip ping and a short bulk transfer, then classifies the
//! link (10GbE / 2.5GbE / 1GbE / Wi-Fi / Other) from measured throughput and
//! latency. Not run continuously.

use crate::identity::NodeId;
use crate::link::traits::{LinkClass, LinkProbe, LinkProbeResult};
use anyhow::{Context, Result};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

const PROBE_PAYLOAD_BYTES: usize = 1 << 20; // 1 MiB bulk transfer
const PING_COUNT: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Concrete link prober using TCP ping + bulk transfer.
pub struct TcpLinkProber {
    timeout: Duration,
}

impl TcpLinkProber {
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
    }

    fn classify(latency_ms: f32, bandwidth_mbps: f32) -> LinkClass {
        // High-throughput, low-latency wired links.
        if bandwidth_mbps >= 8000.0 {
            return LinkClass::TenGbE;
        }
        if bandwidth_mbps >= 2000.0 {
            return LinkClass::G2_5;
        }
        if bandwidth_mbps >= 800.0 {
            return LinkClass::GigE;
        }
        // Low throughput + high latency is characteristic of Wi-Fi.
        if latency_ms > 5.0 && bandwidth_mbps < 800.0 {
            return LinkClass::Wifi;
        }
        LinkClass::Other
    }
}

#[async_trait::async_trait]
impl LinkProbe for TcpLinkProber {
    async fn probe(&self, peer: NodeId, addr: SocketAddr) -> LinkProbeResult {
        let started = Instant::now();
        // Latency: several small round-trips.
        let mut rtts: Vec<f64> = Vec::with_capacity(PING_COUNT);
        for _ in 0..PING_COUNT {
            match self.ping_once(addr) {
                Ok(ms) => rtts.push(ms),
                Err(e) => {
                    return LinkProbeResult {
                        peer_node_id: peer,
                        latency_ms: f32::NAN,
                        bandwidth_mbps: 0.0,
                        class: LinkClass::Other,
                        error: Some(format!("latency probe failed: {e}")),
                        measured_at: chrono::Utc::now().timestamp(),
                    };
                }
            }
        }
        rtts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median_rtt = rtts[rtts.len() / 2];

        // Bandwidth: send a fixed payload and time the echo/ack round-trip.
        let bandwidth_mbps = match self.bulk_probe(addr) {
            Ok(bps) => bps,
            Err(e) => {
                return LinkProbeResult {
                    peer_node_id: peer,
                    latency_ms: median_rtt as f32,
                    bandwidth_mbps: 0.0,
                    class: LinkClass::Other,
                    error: Some(format!("bandwidth probe failed: {e}")),
                    measured_at: chrono::Utc::now().timestamp(),
                };
            }
        };

        LinkProbeResult {
            peer_node_id: peer,
            latency_ms: median_rtt as f32,
            bandwidth_mbps,
            class: Self::classify(median_rtt as f32, bandwidth_mbps),
            error: None,
            measured_at: chrono::Utc::now().timestamp(),
        }
    }
}

impl TcpLinkProber {
    fn ping_once(&self, addr: SocketAddr) -> Result<f64> {
        let start = Instant::now();
        let mut stream = TcpStream::connect_timeout(&addr, self.timeout)
            .with_context(|| format!("connecting to {addr} for ping"))?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        // Send a single byte; peer echo server replies with the same byte.
        stream.write_all(&[0x00])?;
        let mut buf = [0u8; 1];
        stream.read_exact(&mut buf)?;
        Ok(start.elapsed().as_secs_f64() * 1000.0)
    }

    fn bulk_probe(&self, addr: SocketAddr) -> Result<f32> {
        let mut stream = TcpStream::connect_timeout(&addr, self.timeout)
            .with_context(|| format!("connecting to {addr} for bandwidth probe"))?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        let payload = vec![0u8; PROBE_PAYLOAD_BYTES];
        let start = Instant::now();
        stream.write_all(&payload)?;
        let mut buf = [0u8; 8192];
        let mut received = 0usize;
        while received < PROBE_PAYLOAD_BYTES {
            let n = stream.read(&mut buf)?;
            if n == 0 {
                break;
            }
            received += n;
        }
        let elapsed = start.elapsed();
        if elapsed.as_secs_f64() == 0.0 {
            return Ok(0.0);
        }
        let bytes = received as f64;
        let mbps = (bytes * 8.0) / (elapsed.as_secs_f64() * 1_000_000.0);
        Ok(mbps as f32)
    }
}

impl Default for TcpLinkProber {
    fn default() -> Self {
        Self::new(Duration::from_secs(5))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_known() {
        assert_eq!(TcpLinkProber::classify(1.0, 9000.0), LinkClass::TenGbE);
        assert_eq!(TcpLinkProber::classify(1.0, 3000.0), LinkClass::G2_5);
        assert_eq!(TcpLinkProber::classify(1.0, 900.0), LinkClass::GigE);
        assert_eq!(TcpLinkProber::classify(10.0, 400.0), LinkClass::Wifi);
        assert_eq!(TcpLinkProber::classify(1.0, 400.0), LinkClass::Other);
    }
}
