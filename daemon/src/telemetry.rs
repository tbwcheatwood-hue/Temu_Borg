//! WebSocket telemetry fan-out.
//!
//! Samples are published on a broadcast channel. A slow subscriber lags and
//! is skipped; `publish` never waits, so telemetry cannot stall inference.

use crate::hardware::traits::{HardwareSnapshot, InferenceSample, LinkSample, TelemetrySample};
use crate::identity::NodeId;
use crate::link::traits::LinkProbeResult;
use std::sync::Mutex;
use tokio::sync::broadcast;

const CAPACITY: usize = 64;

#[derive(Clone)]
pub struct TelemetryHub {
    tx: broadcast::Sender<TelemetrySample>,
    latest: std::sync::Arc<Mutex<Option<TelemetrySample>>>,
}

impl TelemetryHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(CAPACITY);
        Self {
            tx,
            latest: std::sync::Arc::new(Mutex::new(None)),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TelemetrySample> {
        self.tx.subscribe()
    }

    /// Latest sample published for any node, if one exists.
    pub fn latest(&self) -> Option<TelemetrySample> {
        self.latest.lock().unwrap().clone()
    }

    /// Publish a sample. No listeners is not an error, and this does not block.
    pub fn publish(&self, sample: TelemetrySample) {
        *self.latest.lock().unwrap() = Some(sample.clone());
        let _ = self.tx.send(sample);
    }
}

impl Default for TelemetryHub {
    fn default() -> Self {
        Self::new()
    }
}

/// Build a frame from a real hardware snapshot. `inference` is always absent:
/// this path has no tokens/sec measurement.
pub fn hardware_sample(
    node_id: NodeId,
    hardware: HardwareSnapshot,
    link: Option<&LinkProbeResult>,
) -> TelemetrySample {
    TelemetrySample {
        node_id: node_id.to_hex(),
        timestamp: chrono::Utc::now().timestamp(),
        hardware,
        link: link.filter(|l| l.error.is_none()).map(|l| LinkSample {
            peer_node_id: l.peer_node_id.to_hex(),
            latency_ms: l.latency_ms,
            bandwidth_mbps: l.bandwidth_mbps,
            class: l.class,
            jitter_ms: l.jitter_ms,
            packet_loss_ratio: l.packet_loss_ratio,
            quality_score: l.quality_score,
            quality_tier: l.quality_tier.map(|t| t.to_string()),
            endpoint: l.endpoint.map(|e| e.to_string()),
        }),
        inference: None::<InferenceSample>,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::traits::GpuInfo;

    #[test]
    fn publish_does_not_block_without_a_subscriber_and_keeps_inference_absent() {
        let hub = TelemetryHub::new();
        let mut hw = HardwareSnapshot::default();
        hw.gpus.push(GpuInfo {
            vram_total_bytes: Some(8_000_000_000),
            vram_used_bytes: Some(1_000_000_000),
            ..GpuInfo::default()
        });
        let sample = hardware_sample(NodeId::from_bytes([3u8; 32]), hw, None);
        hub.publish(sample.clone());
        let latest = hub.latest().unwrap();
        assert_eq!(latest.node_id, sample.node_id);
        assert!(latest.inference.is_none());
        assert_eq!(latest.hardware.gpus[0].utilization_percent, None);
        assert_eq!(latest.hardware.gpus[0].temperature_c, None);
    }

    #[tokio::test]
    async fn a_subscriber_receives_the_sample() {
        let hub = TelemetryHub::new();
        let mut rx = hub.subscribe();
        let sample = hardware_sample(NodeId::from_bytes([4u8; 32]), HardwareSnapshot::default(), None);
        hub.publish(sample.clone());
        let got = rx.recv().await.unwrap();
        assert_eq!(got.node_id, sample.node_id);
        assert!(got.inference.is_none());
    }
}
