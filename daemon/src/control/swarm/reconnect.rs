//! Per-peer reconnect schedule. A dropped peer stays registered and is probed
//! again on a jittered backoff until a stored address answers.

use super::SwarmControl;
use crate::identity::NodeId;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// `1s -> 2s -> 5s -> 15s -> 30s`, then the cap.
const RECONNECT_STEPS_MS: [u64; 5] = [1_000, 2_000, 5_000, 15_000, 30_000];

#[derive(Debug, Clone)]
pub(super) struct ReconnectSlot {
    pub attempt: u32,
    pub not_before: Instant,
}

/// Base delay for `attempt` before jitter, in milliseconds.
pub fn reconnect_base_ms(attempt: u32) -> u64 {
    let idx = usize::try_from(attempt).unwrap_or(usize::MAX).min(RECONNECT_STEPS_MS.len() - 1);
    RECONNECT_STEPS_MS[idx]
}

/// Base delay plus about ±20% jitter. `jitter_unit` is any changing integer.
pub fn reconnect_delay(attempt: u32, jitter_unit: u64) -> Duration {
    let base = reconnect_base_ms(attempt);
    let span = (base / 5).max(1);
    let delta = jitter_unit % (span.saturating_mul(2).saturating_add(1));
    let signed = delta as i64 - span as i64;
    Duration::from_millis((base as i64 + signed).max(200) as u64)
}

fn jitter_unit(attempt: u32, node_id: NodeId) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()))
        .unwrap_or(1);
    nanos
        .wrapping_add(u64::from(attempt).wrapping_mul(17))
        .wrapping_add(u64::from(node_id.0[0]))
}

impl SwarmControl {
    pub(super) fn arm_reconnect(&self, node_id: NodeId) {
        let mut slots = self.reconnect.lock().expect("reconnect lock");
        slots.entry(node_id).or_insert_with(|| ReconnectSlot {
            attempt: 0,
            not_before: Instant::now() + reconnect_delay(0, jitter_unit(0, node_id)),
        });
    }

    pub fn clear_reconnect(&self, node_id: NodeId) {
        self.reconnect.lock().expect("reconnect lock").remove(&node_id);
    }

    /// Peers whose backoff has elapsed and that are still reconnecting.
    pub fn due_reconnects(&self) -> Vec<NodeId> {
        let now = Instant::now();
        let due: Vec<NodeId> = {
            let slots = self.reconnect.lock().expect("reconnect lock");
            slots
                .iter()
                .filter(|(_, slot)| slot.not_before <= now)
                .map(|(id, _)| *id)
                .collect()
        };
        due.into_iter()
            .filter(|id| self.connection_state(id) == Some(super::types::ConnectionState::Reconnecting))
            .collect()
    }

    pub fn reconnect_attempt(&self, node_id: &NodeId) -> Option<u32> {
        self.reconnect
            .lock()
            .expect("reconnect lock")
            .get(node_id)
            .map(|slot| slot.attempt)
    }

    /// Push the next probe out by the jittered backoff for this peer.
    pub fn bump_reconnect(&self, node_id: NodeId) {
        let mut slots = self.reconnect.lock().expect("reconnect lock");
        let slot = slots.entry(node_id).or_insert(ReconnectSlot {
            attempt: 0,
            not_before: Instant::now(),
        });
        slot.attempt = slot.attempt.saturating_add(1);
        let attempt = slot.attempt;
        slot.not_before = Instant::now() + reconnect_delay(attempt, jitter_unit(attempt, node_id));
    }

    /// Make a reconnecting peer eligible for the next supervisor pass.
    pub fn schedule_reconnect_now(&self, node_id: NodeId) {
        let mut slots = self.reconnect.lock().expect("reconnect lock");
        let slot = slots.entry(node_id).or_insert(ReconnectSlot {
            attempt: 0,
            not_before: Instant::now(),
        });
        slot.not_before = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_steps_then_caps() {
        assert_eq!(reconnect_base_ms(0), 1_000);
        assert_eq!(reconnect_base_ms(1), 2_000);
        assert_eq!(reconnect_base_ms(2), 5_000);
        assert_eq!(reconnect_base_ms(3), 15_000);
        assert_eq!(reconnect_base_ms(4), 30_000);
        assert_eq!(reconnect_base_ms(9), 30_000);
    }

    #[test]
    fn jitter_stays_near_the_base_delay() {
        for attempt in 0..5 {
            let base = reconnect_base_ms(attempt);
            for unit in [0, 1, 17, 999, u64::MAX / 3] {
                let delay = reconnect_delay(attempt, unit);
                let ms = delay.as_millis() as u64;
                let span = base / 5;
                assert!(ms + 1 >= base - span, "{ms} vs {base}");
                assert!(ms <= base + span, "{ms} vs {base}");
            }
        }
    }
}
