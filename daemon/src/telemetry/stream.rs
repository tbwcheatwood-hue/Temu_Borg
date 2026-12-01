//! Telemetry service: fan-out of `TelemetrySample` to WebSocket subscribers.

use crate::hardware::traits::TelemetrySample;
use std::sync::RwLock;
use tokio::sync::mpsc;

pub struct TelemetryService {
    subscribers: RwLock<Vec<mpsc::UnboundedSender<TelemetrySample>>>,
}

impl TelemetryService {
    pub fn new() -> Self {
        Self {
            subscribers: RwLock::new(Vec::new()),
        }
    }

    /// Subscribe to telemetry samples. Returns a receiver; the caller drives
    /// a WebSocket send loop from it.
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<TelemetrySample> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.subscribers.write().unwrap().push(tx);
        rx
    }

    /// Publish a sample to all live subscribers; drops dead channels.
    pub fn publish(&self, sample: TelemetrySample) {
        let subs = self.subscribers.read().unwrap();
        let mut dead: Vec<usize> = Vec::new();
        for (i, tx) in subs.iter().enumerate() {
            if tx.send(sample.clone()).is_err() {
                dead.push(i);
            }
        }
        if !dead.is_empty() {
            let mut subs = self.subscribers.write().unwrap();
            for i in dead.into_iter().rev() {
                subs.remove(i);
            }
        }
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscribers.read().unwrap().len()
    }
}

impl Default for TelemetryService {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::traits::{GpuInfo, HardwareSnapshot};
    use crate::identity::NodeId;

    #[test]
    fn publish_reaches_subscriber() {
        let svc = TelemetryService::new();
        let mut rx = svc.subscribe();
        let sample = TelemetrySample {
            node_id: NodeId::from_bytes([1u8; 32]).to_hex(),
            timestamp: chrono::Utc::now().timestamp(),
            hardware: HardwareSnapshot::default(),
            link: None,
            inference: None,
        };
        svc.publish(sample.clone());
        let got = rx.try_recv().unwrap();
        assert_eq!(got.node_id, sample.node_id);
    }

    #[test]
    fn dead_subscriber_dropped() {
        let svc = TelemetryService::new();
        let rx1 = svc.subscribe();
        let mut rx2 = svc.subscribe();
        drop(rx1);
        let sample = TelemetrySample {
            node_id: "x".into(),
            timestamp: 0,
            hardware: HardwareSnapshot::default(),
            link: None,
            inference: None,
        };
        svc.publish(sample);
        assert!(rx2.try_recv().is_ok());
        assert_eq!(svc.subscriber_count(), 1);
    }
}
