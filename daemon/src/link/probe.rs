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
        self.probe_blocking(peer, addr)
    }
}

impl TcpLinkProber {
    /// Measure the gateway at `addr`. Latency is the TCP handshake time.
    /// Bandwidth is the upload rate of `POST /api/node/probe`. A failure is
    /// reported in `error` and is not a speed.
    pub fn probe_blocking(&self, peer: NodeId, addr: SocketAddr) -> LinkProbeResult {
        let mut rtts: Vec<f64> = Vec::with_capacity(PING_COUNT);
        for _ in 0..PING_COUNT {
            match self.connect_rtt(addr) {
                Ok(ms) => rtts.push(ms),
                Err(e) => {
                    return LinkProbeResult {
                        peer_node_id: peer,
                        latency_ms: 0.0,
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

        let bandwidth_mbps = match self.upload_probe(addr) {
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

    fn connect_rtt(&self, addr: SocketAddr) -> Result<f64> {
        let start = Instant::now();
        let stream = TcpStream::connect_timeout(&addr, self.timeout)
            .with_context(|| format!("connecting to {addr}"))?;
        drop(stream);
        Ok(start.elapsed().as_secs_f64() * 1000.0)
    }

    /// Time an HTTP upload. The body is not echoed; throughput is bytes sent
    /// divided by time until the peer answers.
    fn upload_probe(&self, addr: SocketAddr) -> Result<f32> {
        let mut stream = TcpStream::connect_timeout(&addr, self.timeout)
            .with_context(|| format!("connecting to {addr} for bandwidth probe"))?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        let payload = vec![0u8; PROBE_PAYLOAD_BYTES];
        let header = format!(
            "POST /api/node/probe HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        let start = Instant::now();
        stream.write_all(header.as_bytes())?;
        stream.write_all(&payload)?;
        let mut buf = [0u8; 1024];
        let n = stream.read(&mut buf)?;
        let elapsed = start.elapsed().as_secs_f64();
        let response = String::from_utf8_lossy(&buf[..n]);
        if !response.starts_with("HTTP/1.1 200") && !response.starts_with("HTTP/1.0 200") {
            anyhow::bail!("probe endpoint refused the upload");
        }
        if elapsed == 0.0 {
            return Ok(0.0);
        }
        let mbps = (payload.len() as f64 * 8.0) / (elapsed * 1_000_000.0);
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
