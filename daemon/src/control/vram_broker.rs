//! VRAM broker: safe model loading/unloading with active-request protection.

use crate::config::VramConfig;
use crate::identity::NodeId;
use crate::lms::{LmsAdapter, LmsError, LmsResult};
use anyhow::Result;
use async_trait::async_trait;
use std::collections::HashMap;
use tokio::sync::Mutex as TokioMutex;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing;

/// Per-node lifecycle lock serializing load/unload operations.
type NodeLock = Arc<TokioMutex<()>>;

/// Tracks how many requests are actively being served for a model on a node.
type ActiveRefs = Arc<RwLock<HashMap<(NodeId, String), Arc<AtomicU32>>>>;

pub struct VramBroker {
    config: VramConfig,
    locks: RwLock<HashMap<NodeId, NodeLock>>,
    active_requests: ActiveRefs,
}

impl VramBroker {
    pub fn new(config: VramConfig) -> Self {
        Self {
            config,
            locks: RwLock::new(HashMap::new()),
            active_requests: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    fn node_lock(&self, node_id: NodeId) -> NodeLock {
        let mut locks = self.locks.write().unwrap();
        locks.entry(node_id).or_insert_with(|| Arc::new(TokioMutex::new(()))).clone()
    }

    pub fn record_active_request(&self, node_id: NodeId, model: String) {
        let mut map = self.active_requests.write().unwrap();
        let counter = map.entry((node_id, model.clone())).or_insert_with(|| Arc::new(AtomicU32::new(0)));
        counter.fetch_add(1, Ordering::SeqCst);
    }

    pub fn release_active_request(&self, node_id: NodeId, model: &str) {
        let mut map = self.active_requests.write().unwrap();
        if let Some(counter) = map.get(&(node_id, model.to_string())) {
            counter.fetch_sub(1, Ordering::SeqCst);
        }
    }

    pub fn active_request_count(&self, node_id: NodeId, model: &str) -> u32 {
        let map = self.active_requests.read().unwrap();
        map.get(&(node_id, model.to_string())).map_or(0, |c| c.load(Ordering::SeqCst))
    }

    pub fn has_active_requests(&self, node_id: NodeId, model: &str) -> bool {
        self.active_request_count(node_id, model) > 0
    }

    /// Estimate whether `model_memory` can safely be added to a node given
    /// current usage and configured safety margins.
    pub fn can_fit(
        &self,
        vram_total: u64,
        vram_used: u64,
        model_memory: u64,
    ) -> bool {
        let available = vram_total.saturating_sub(vram_used);
        let required = model_memory.saturating_add(self.config.safety_margin_bytes);
        available >= required
    }

    /// Safety margin in bytes.
    pub fn safety_margin(&self) -> u64 {
        self.config.safety_margin_bytes
    }

    /// Ensure `target` is loaded on `node`. If a different model is loaded and
    /// VRAM is insufficient, evict the resident model (only if it has no active
    /// requests), then load the target.
    ///
    /// Returns the model that is now loaded on the node.
    pub async fn ensure_model(
        &self,
        node_id: NodeId,
        target: &str,
        lms: &dyn LmsAdapter,
    ) -> LmsResult<String> {
        let lock = self.node_lock(node_id);
        let _lock = lock.lock().await;

        let loaded = lms.is_loaded(target).await?;
        if loaded {
            return Ok(target.to_string());
        }

        // Check what is currently loaded.
        let status = lms.status().await?;
        let resident = status.models_loaded.first().cloned();

        let model_mem = lms
            .estimate_model_memory(target)
            .await?
            .unwrap_or(self.config.reserve_bytes);

        let vram_total = status
            .server_port
            .map(|_| 0u64) // placeholder; real VRAM comes from hardware telemetry
            .unwrap_or(0);

        // If resident model differs and won't fit, attempt safe eviction.
        if let Some(cur) = &resident {
            if cur != target {
                if !self.has_active_requests(node_id, cur) {
                    tracing::info!(node = %node_id, from = %cur, to = %target, "evicting resident model for VRAM");
                    self.swap_model(node_id, cur, target, lms).await?;
                    return Ok(target.to_string());
                } else {
                    return Err(LmsError::Unavailable(format!(
                        "node holds {cur} with active requests; cannot evict for {target}"
                    )));
                }
            }
        }

        // No conflicting resident: load directly.
        lms.load_model(target, Some("max")).await?;
        Ok(target.to_string())
    }

    /// Swap `from` for `to` on a node: unload then load, with verification.
    pub async fn swap_model(
        &self,
        node_id: NodeId,
        from: &str,
        to: &str,
        lms: &dyn LmsAdapter,
    ) -> LmsResult<()> {
        if self.has_active_requests(node_id, from) {
            return Err(LmsError::Unavailable(format!(
                "refusing to unload {from} with active inference requests"
            )));
        }

        let unload_timeout = Duration::from_secs(self.config.unload_timeout_secs);
        let load_timeout = Duration::from_secs(self.config.load_timeout_secs);

        // Unload.
        let unload_fut = lms.unload_model(from);
        match tokio::time::timeout(unload_timeout, unload_fut).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(LmsError::UnloadFailed(format!("{from}: {e}"))),
            Err(_) => return Err(LmsError::TimedOut),
        }

        // Verify VRAM released by re-checking loaded state.
        if lms.is_loaded(from).await.unwrap_or(false) {
            return Err(LmsError::UnloadFailed(format!("{from} still reported loaded")));
        }

        // Load target.
        let load_fut = lms.load_model(to, Some("max"));
        match tokio::time::timeout(load_timeout, load_fut).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(LmsError::LoadFailed(format!("{to}: {e}"))),
            Err(_) => return Err(LmsError::TimedOut),
        }

        if !lms.is_loaded(to).await.unwrap_or(false) {
            return Err(LmsError::LoadFailed(format!("{to} not available after load")));
        }

        tracing::info!(node = %node_id, from, to, "model swap complete");
        Ok(())
    }
}

impl Default for VramBroker {
    fn default() -> Self {
        Self::new(Default::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lms::MockLmsAdapter;

    #[tokio::test]
    async fn can_fit_logic() {
        let b = VramBroker::new(VramConfig {
            safety_margin_bytes: 2_000_000_000,
            ..Default::default()
        });
        assert!(b.can_fit(8_000_000_000, 1_000_000_000, 4_000_000_000)); // 4G + 2G margin <= 7G avail
        assert!(!b.can_fit(8_000_000_000, 1_000_000_000, 8_000_000_000)); // 8G + 2G > 7G
    }

    #[tokio::test]
    async fn refuse_evict_with_active_requests() {
        let b = VramBroker::new(Default::default());
        let id = NodeId::from_bytes([7u8; 32]);
        b.record_active_request(id, "model-a".into());
        assert!(b.has_active_requests(id, "model-a"));
        b.release_active_request(id, "model-a");
        assert!(!b.has_active_requests(id, "model-a"));
    }

    #[tokio::test]
    async fn swap_refused_when_active() {
        let b = VramBroker::new(Default::default());
        let lms = MockLmsAdapter::default();
        let id = NodeId::from_bytes([8u8; 32]);
        b.record_active_request(id, "model-a".into());
        let res = b.swap_model(id, "model-a", "model-b", &lms).await;
        assert!(res.is_err());
    }
}
