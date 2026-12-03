//! Link prober: measures latency, jitter, packet loss, connect time, and
//! bandwidth to a peer endpoint.
//!
//! Runs multiple TCP round-trip pings (collecting jitter and loss) and an
//! optional short bulk upload to `/api/node/probe`, then classifies the link
//! (`10GbE` / `2.5GbE` / `1GbE` / `Wi-Fi` / `other`) strictly from real
//! observations.

use crate::identity::NodeId;
use crate::link::quality::{classify_link_class, EndpointQualityTracker, LinkQualityTier};
use crate::link::traits::{LinkClass, LinkProbe, LinkProbeResult};
use anyhow::{Context, Result};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

const PROBE_PAYLOAD_BYTES: usize = 1 << 20; // 1 MiB bulk transfer
const PING_COUNT: usize = 5;

/// Concrete link prober using TCP ping + optional bulk transfer.
pub struct TcpLinkProber {
    timeout: Duration,
}

impl TcpLinkProber {
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
    }

    pub fn classify(latency_ms: f32, bandwidth_mbps: f32) -> LinkClass {
        classify_link_class(latency_ms, bandwidth_mbps)
    }
}

#[async_trait::async_trait]
impl LinkProbe for TcpLinkProber {
    async fn probe(&self, peer: NodeId, addr: SocketAddr) -> LinkProbeResult {
        let timeout = self.timeout;
        match tokio::task::spawn_blocking(move || Self::new(timeout).probe_blocking(peer, addr)).await {
            Ok(result) => result,
            Err(e) => LinkProbeResult {
                peer_node_id: peer,
                latency_ms: 0.0,
                bandwidth_mbps: 0.0,
                class: LinkClass::Other,
                error: Some(format!("probe task failed: {e}")),
                measured_at: chrono::Utc::now().timestamp(),
                endpoint: Some(addr),
                jitter_ms: None,
                packet_loss_ratio: Some(1.0),
                connect_time_ms: None,
                quality_score: Some(0.0),
                quality_tier: Some(LinkQualityTier::Unavailable),
            },
        }
    }
}

impl TcpLinkProber {
    /// Measure the gateway at `addr`: TCP RTT/jitter/loss plus a 1 MiB upload probe.
    pub fn probe_blocking(&self, peer: NodeId, addr: SocketAddr) -> LinkProbeResult {
        self.run_probe(peer, addr, true)
    }

    /// Lightweight probe: measures TCP RTT, jitter, packet loss, and connect time
    /// without transferring 1 MiB of bulk payload.
    pub fn probe_lightweight(&self, peer: NodeId, addr: SocketAddr) -> LinkProbeResult {
        self.run_probe(peer, addr, false)
    }

    fn run_probe(&self, peer: NodeId, addr: SocketAddr, measure_bandwidth: bool) -> LinkProbeResult {
        let mut ok_rtts: Vec<f64> = Vec::with_capacity(PING_COUNT);
        let mut failures = 0usize;
        let mut last_err: Option<String> = None;

        for _ in 0..PING_COUNT {
            match self.connect_rtt(addr) {
                Ok(ms) => ok_rtts.push(ms),
                Err(e) => {
                    failures += 1;
                    last_err = Some(e.to_string());
                }
            }
        }

        if ok_rtts.is_empty() {
            return LinkProbeResult {
                peer_node_id: peer,
                latency_ms: 0.0,
                bandwidth_mbps: 0.0,
                class: LinkClass::Other,
                error: Some(format!(
                    "latency probe failed ({failures}/{PING_COUNT} failed): {}",
                    last_err.unwrap_or_default()
                )),
                measured_at: chrono::Utc::now().timestamp(),
                endpoint: Some(addr),
                jitter_ms: None,
                packet_loss_ratio: Some(1.0),
                connect_time_ms: None,
                quality_score: Some(0.0),
                quality_tier: Some(LinkQualityTier::Unavailable),
            };
        }

        let jitter_ms = if ok_rtts.len() >= 2 {
            let sum_diff: f64 = ok_rtts.windows(2).map(|w| (w[1] - w[0]).abs()).sum();
            Some((sum_diff / (ok_rtts.len() - 1) as f64) as f32)
        } else {
            None
        };
        ok_rtts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median_rtt = ok_rtts[ok_rtts.len() / 2] as f32;
        let loss_ratio = (failures as f32) / (PING_COUNT as f32);

        let mut error = None;
        let bandwidth_mbps = if measure_bandwidth && loss_ratio < 0.6 {
            match self.upload_probe(addr) {
                Ok(bps) => bps,
                Err(e) => {
                    error = Some(format!("bandwidth probe failed: {e}"));
                    0.0
                }
            }
        } else {
            0.0
        };

        let class = if bandwidth_mbps > 0.0 {
            Self::classify(median_rtt, bandwidth_mbps)
        } else {
            LinkClass::Other
        };

        let mut tracker = EndpointQualityTracker::new();
        for _ in 0..ok_rtts.len() {
            tracker.record_sample(
                true,
                Some(median_rtt),
                Some(median_rtt),
                None,
                (bandwidth_mbps > 0.0).then_some(bandwidth_mbps),
                None,
            );
        }
        for _ in 0..failures {
            tracker.record_sample(false, None, None, None, None, last_err.clone());
        }
        let metrics = tracker.metrics();

        LinkProbeResult {
            peer_node_id: peer,
            latency_ms: median_rtt,
            bandwidth_mbps,
            class,
            error,
            measured_at: chrono::Utc::now().timestamp(),
            endpoint: Some(addr),
            jitter_ms,
            packet_loss_ratio: Some(loss_ratio),
            connect_time_ms: Some(median_rtt),
            quality_score: Some(metrics.quality_score),
            quality_tier: Some(metrics.quality_tier),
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

    #[tokio::test]
    async fn lightweight_probe_measures_loopback_listener() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _accept = std::thread::spawn(move || {
            for _ in 0..PING_COUNT {
                let _ = listener.accept();
            }
        });
        let prober = TcpLinkProber::new(Duration::from_secs(2));
        let res = tokio::task::spawn_blocking(move || {
            prober.probe_lightweight(NodeId::from_bytes([1u8; 32]), addr)
        })
        .await
        .unwrap();
        assert!(res.error.is_none());
        assert_eq!(res.packet_loss_ratio, Some(0.0));
        assert!(res.latency_ms >= 0.0);
        assert!(res.jitter_ms.is_some());
        assert!(res.quality_score.unwrap() > 0.7);
    }
}
