//! VRAM broker: safe model loading/unloading with active-request protection.
//!
//! Runs on the node that owns the LM Studio instance. Loading a model may
//! require evicting what is resident; a resident model is only ever unloaded
//! when it has no active requests, and a load only proceeds when the target
//! fits in VRAM alongside the configured safety margin.

use crate::config::VramConfig;
use crate::hardware::traits::HardwareAdapter;
use crate::identity::NodeId;
use crate::lms::{LmsAdapter, LmsError};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as TokioMutex, Notify};
use tracing::info;

/// Per-node lifecycle lock serializing load/unload operations.
type NodeLock = Arc<TokioMutex<()>>;

/// Tracks how many requests are actively being served for a model on a node.
type ActiveRefs = Arc<RwLock<HashMap<(NodeId, String), Arc<AtomicU32>>>>;

/// Why a model could not be made ready on a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureError {
    /// A resident model is serving requests and cannot be evicted.
    Busy(String),
    /// Node has `lock_loaded_model = true` or eviction would touch a pinned model.
    ModelLocked(String),
    /// Per-node model-swap cooldown is still active.
    CooldownActive { remaining_secs: u64 },
    /// Free VRAM is below the configured floor.
    VramFloorBreached { free_mb: u64, required_floor_mb: u64 },
    /// Even with every idle resident evicted, the target does not fit.
    DoesNotFit { required: u64, available: u64 },
    /// Larger than the whole accelerator: no amount of eviction could help.
    TooLargeForNode { required: u64, total: u64 },
    /// No size estimate for the target, so the margin cannot be checked.
    UnknownSize(String),
    /// Upstream LM Studio failure.
    Lms(LmsError),
}

impl std::fmt::Display for EnsureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EnsureError::Busy(m) => write!(f, "node is serving '{m}'; cannot evict it right now"),
            EnsureError::ModelLocked(m) => write!(f, "model swap refused: '{m}' is locked or pinned on this node"),
            EnsureError::CooldownActive { remaining_secs } => {
                write!(f, "model swap cooldown active ({remaining_secs}s remaining)")
            }
            EnsureError::VramFloorBreached { free_mb, required_floor_mb } => write!(
                f,
                "free VRAM ({free_mb} MB) is below the required floor ({required_floor_mb} MB)"
            ),
            EnsureError::DoesNotFit { required, available } => write!(
                f,
                "model needs {required} bytes including the safety margin but only {available} bytes of VRAM are free"
            ),
            EnsureError::TooLargeForNode { required, total } => write!(
                f,
                "model needs {required} bytes including the safety margin but this node's GPU only has {total} bytes"
            ),
            EnsureError::UnknownSize(m) => write!(f, "no size estimate for '{m}'; refusing to load blind"),
            EnsureError::Lms(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for EnsureError {}

impl From<LmsError> for EnsureError {
    fn from(e: LmsError) -> Self {
        EnsureError::Lms(e)
    }
}

/// What `ensure_model` had to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureOutcome {
    AlreadyLoaded,
    Loaded { evicted: Vec<String> },
}

/// RAII guard that tracks an active request in `VramBroker` and decrements it
/// cleanly on scope exit, early return, future cancellation, or panic unwind.
pub struct ActiveRequestGuard {
    active_requests: ActiveRefs,
    slot_notify: Arc<Notify>,
    node_id: NodeId,
    model: String,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        {
            let map = self.active_requests.read().unwrap();
            if let Some(counter) = map.get(&(self.node_id, self.model.clone())) {
                let _ = counter.try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                    Some(v.saturating_sub(1))
                });
            }
        }
        self.slot_notify.notify_waiters();
    }
}

pub struct VramBroker {
    config: VramConfig,
    locks: RwLock<HashMap<NodeId, NodeLock>>,
    active_requests: ActiveRefs,
    locked_nodes: RwLock<HashSet<NodeId>>,
    pinned_models: RwLock<HashMap<NodeId, Vec<String>>>,
    last_swap: RwLock<HashMap<NodeId, Instant>>,
    vram_floor_percent: RwLock<f32>,
    vram_floor_min_mb: RwLock<u64>,
    slot_notify: Arc<Notify>,
}

impl VramBroker {
    pub fn new(config: VramConfig) -> Self {
        Self {
            config,
            locks: RwLock::new(HashMap::new()),
            active_requests: Arc::new(RwLock::new(HashMap::new())),
            locked_nodes: RwLock::new(HashSet::new()),
            pinned_models: RwLock::new(HashMap::new()),
            last_swap: RwLock::new(HashMap::new()),
            vram_floor_percent: RwLock::new(15.0),
            vram_floor_min_mb: RwLock::new(1536),
            slot_notify: Arc::new(Notify::new()),
        }
    }

    pub fn set_vram_floor(&self, percent: f32, min_mb: u64) {
        *self.vram_floor_percent.write().unwrap() = percent;
        *self.vram_floor_min_mb.write().unwrap() = min_mb;
    }

    pub fn vram_floor(&self) -> (f32, u64) {
        (
            *self.vram_floor_percent.read().unwrap(),
            *self.vram_floor_min_mb.read().unwrap(),
        )
    }

    fn check_vram_floor(&self, vram_total: u64, vram_used: u64) -> Result<(), EnsureError> {
        if vram_total == 0 {
            return Ok(());
        }
        let (pct, min_mb) = self.vram_floor();
        let floor = crate::data::routing::vram_floor_bytes(vram_total, pct, min_mb);
        let free = vram_total.saturating_sub(vram_used);
        if free < floor {
            return Err(EnsureError::VramFloorBreached {
                free_mb: free / (1024 * 1024),
                required_floor_mb: floor / (1024 * 1024),
            });
        }
        Ok(())
    }

    pub fn set_node_locked(&self, node_id: NodeId, locked: bool) {
        let mut set = self.locked_nodes.write().unwrap();
        if locked {
            set.insert(node_id);
        } else {
            set.remove(&node_id);
        }
    }

    pub fn is_node_locked(&self, node_id: NodeId) -> bool {
        self.locked_nodes.read().unwrap().contains(&node_id)
    }

    pub fn set_pinned_models(&self, node_id: NodeId, models: Vec<String>) {
        self.pinned_models.write().unwrap().insert(node_id, models);
    }

    pub fn pinned_models(&self, node_id: NodeId) -> Vec<String> {
        self.pinned_models
            .read()
            .unwrap()
            .get(&node_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn total_active_requests(&self) -> usize {
        self.active_requests
            .read()
            .unwrap()
            .values()
            .map(|c| c.load(Ordering::SeqCst) as usize)
            .sum()
    }

    pub fn is_model_pinned(&self, node_id: NodeId, model: &str) -> bool {
        self.pinned_models
            .read()
            .unwrap()
            .get(&node_id)
            .is_some_and(|list| list.iter().any(|m| m == model))
    }

    pub fn cooldown_remaining(&self, node_id: NodeId) -> Option<Duration> {
        let secs = self.config.model_swap_cooldown_secs;
        if secs == 0 {
            return None;
        }
        let cooldown = Duration::from_secs(secs);
        let guard = self.last_swap.read().unwrap();
        let last = guard.get(&node_id)?;
        cooldown.checked_sub(last.elapsed()).filter(|rem| !rem.is_zero())
    }

    pub fn record_swap(&self, node_id: NodeId) {
        self.last_swap.write().unwrap().insert(node_id, Instant::now());
    }

    pub fn in_flight_count(&self, node_id: NodeId) -> u32 {
        self.active_requests
            .read()
            .unwrap()
            .iter()
            .filter(|((n, _), _)| *n == node_id)
            .map(|(_, c)| c.load(Ordering::SeqCst))
            .sum()
    }

    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.slot_notify.notified()
    }

    fn node_lock(&self, node_id: NodeId) -> NodeLock {
        let mut locks = self.locks.write().unwrap();
        locks.entry(node_id).or_insert_with(|| Arc::new(TokioMutex::new(()))).clone()
    }

    pub fn acquire_request_guard(&self, node_id: NodeId, model: String) -> ActiveRequestGuard {
        self.record_active_request(node_id, model.clone());
        ActiveRequestGuard {
            active_requests: Arc::clone(&self.active_requests),
            slot_notify: Arc::clone(&self.slot_notify),
            node_id,
            model,
        }
    }

    /// Atomically reserve an active-request slot iff current in-flight requests
    /// on `node_id` are strictly below `limit` (`limit == 0` is unlimited).
    pub fn try_acquire_request_guard(
        &self,
        node_id: NodeId,
        model: String,
        limit: usize,
    ) -> Option<ActiveRequestGuard> {
        let mut map = self.active_requests.write().unwrap();
        let in_flight: u32 = map
            .iter()
            .filter(|((n, _), _)| *n == node_id)
            .map(|(_, c)| c.load(Ordering::SeqCst))
            .sum();
        if limit > 0 && (in_flight as usize) >= limit {
            return None;
        }
        let counter = map
            .entry((node_id, model.clone()))
            .or_insert_with(|| Arc::new(AtomicU32::new(0)));
        counter.fetch_add(1, Ordering::SeqCst);
        Some(ActiveRequestGuard {
            active_requests: Arc::clone(&self.active_requests),
            slot_notify: Arc::clone(&self.slot_notify),
            node_id,
            model,
        })
    }

    pub fn record_active_request(&self, node_id: NodeId, model: String) {
        let mut map = self.active_requests.write().unwrap();
        let counter = map.entry((node_id, model.clone())).or_insert_with(|| Arc::new(AtomicU32::new(0)));
        counter.fetch_add(1, Ordering::SeqCst);
    }

    pub fn release_active_request(&self, node_id: NodeId, model: &str) {
        {
            let map = self.active_requests.read().unwrap();
            if let Some(counter) = map.get(&(node_id, model.to_string())) {
                let _ = counter.try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                    Some(v.saturating_sub(1))
                });
            }
        }
        self.slot_notify.notify_waiters();
    }

    pub fn active_request_count(&self, node_id: NodeId, model: &str) -> u32 {
        let map = self.active_requests.read().unwrap();
        map.get(&(node_id, model.to_string())).map_or(0, |c| c.load(Ordering::SeqCst))
    }

    pub fn has_active_requests(&self, node_id: NodeId, model: &str) -> bool {
        self.active_request_count(node_id, model) > 0
    }

    /// Models on `node_id` with in-flight requests, with their counts.
    pub fn active_requests_on(&self, node_id: NodeId) -> Vec<(String, u32)> {
        self.active_requests
            .read()
            .unwrap()
            .iter()
            .filter(|((n, _), _)| *n == node_id)
            .map(|((_, m), c)| (m.clone(), c.load(Ordering::SeqCst)))
            .filter(|(_, c)| *c > 0)
            .collect()
    }

    /// Whether `model_memory` plus the safety margin fits in free VRAM.
    pub fn can_fit(&self, vram_total: u64, vram_used: u64, model_memory: u64) -> bool {
        let available = vram_total.saturating_sub(vram_used);
        let required = model_memory.saturating_add(self.config.safety_margin_bytes);
        available >= required
    }

    /// Safety margin in bytes.
    pub fn safety_margin(&self) -> u64 {
        self.config.safety_margin_bytes
    }

    /// RAM that must stay free. A zero config value means 2 GiB.
    pub fn ram_reserve(&self) -> u64 {
        if self.config.ram_reserve_bytes == 0 { 2 * 1024 * 1024 * 1024 } else { self.config.ram_reserve_bytes }
    }

    /// Make sure `target` is loaded on this node's LM Studio instance.
    ///
    /// Idle resident models are evicted one at a time until the target fits
    /// with the safety margin; a resident with active requests is never
    /// touched and fails the attempt with `Busy`. Unloads and loads are
    /// time-bounded and verified afterwards. Without a GPU there is no VRAM
    /// budget to protect, so the fit check is skipped.
    pub async fn ensure_model(
        &self,
        node_id: NodeId,
        target: &str,
        lms: &dyn LmsAdapter,
        hardware: &dyn HardwareAdapter,
    ) -> Result<EnsureOutcome, EnsureError> {
        let lock = self.node_lock(node_id);
        let _lock = lock.lock().await;

        let status = lms.status().await?;
        if status.models_loaded.iter().any(|m| m == target) {
            return Ok(EnsureOutcome::AlreadyLoaded);
        }

        if self.is_node_locked(node_id) {
            if !status.models_loaded.is_empty() {
                return Err(EnsureError::ModelLocked(status.models_loaded[0].clone()));
            }
            let pinned = self.pinned_models(node_id);
            if !pinned.is_empty() && !pinned.iter().any(|m| m == target) {
                return Err(EnsureError::ModelLocked(pinned[0].clone()));
            }
        }

        if let Some(remaining) = self.cooldown_remaining(node_id) {
            return Err(EnsureError::CooldownActive {
                remaining_secs: remaining.as_secs().max(1),
            });
        }

        let model_mem = lms.estimate_model_memory(target).await?;
        let Some(model_mem) = model_mem else {
            return Err(EnsureError::UnknownSize(target.to_string()));
        };

        // A model that cannot sit entirely on one empty GPU may still load
        // through LM Studio's `--gpu` offload ratio when measured RAM can hold
        // the overflow. Unknown RAM is not treated as free space, and the two
        // cards are not added together.
        let snapshot = hardware.snapshot().await;
        let (vram_total, vram_used) = freest_gpu(&snapshot);
        if vram_total > 0 && !self.can_fit(vram_total, 0, model_mem) {
            let free = vram_total.saturating_sub(vram_used);
            let budget = free.saturating_sub(self.safety_margin());
            let overflow = model_mem.saturating_sub(budget);
            if host_room(&snapshot, self.ram_reserve()).is_some_and(|room| room >= overflow) {
                self.check_vram_floor(vram_total, vram_used)?;
                let arg = crate::orchestrator::gpu::GpuScheduler::gpu_offload_arg(budget, model_mem);
                return self.finish_load(node_id, target, &arg, lms, Vec::new()).await;
            }
            return Err(EnsureError::TooLargeForNode {
                required: model_mem.saturating_add(self.config.safety_margin_bytes),
                total: vram_total,
            });
        }

        let mut residents: Vec<String> = status
            .models_loaded
            .into_iter()
            .filter(|m| m != target)
            .collect();
        let mut evicted = Vec::new();

        // Decide before touching anything: if eviction is needed and the idle
        // residents together cannot free enough, refuse now rather than evict
        // some of them and fail halfway.
        let (vram_total, vram_used) = accelerator_vram(hardware).await;
        if vram_total > 0 && !self.can_fit(vram_total, vram_used, model_mem) {
            let needed = model_mem
                .saturating_add(self.config.safety_margin_bytes)
                .saturating_sub(vram_total.saturating_sub(vram_used));
            let mut idle_free = 0u64;
            let mut first_busy: Option<String> = None;
            let mut first_pinned: Option<String> = None;
            for resident in &residents {
                if self.has_active_requests(node_id, resident) {
                    first_busy.get_or_insert_with(|| resident.clone());
                } else if self.is_model_pinned(node_id, resident) {
                    first_pinned.get_or_insert_with(|| resident.clone());
                } else {
                    idle_free = idle_free.saturating_add(
                        lms.estimate_model_memory(resident).await?.unwrap_or(0),
                    );
                }
            }
            if idle_free < needed {
                if let Some(pinned) = first_pinned {
                    return Err(EnsureError::ModelLocked(pinned));
                }
                if let Some(busy) = first_busy {
                    if let Some(arg) = self.spill_arg(hardware, model_mem).await {
                        self.check_vram_floor(vram_total, vram_used)?;
                        return self.finish_load(node_id, target, &arg, lms, Vec::new()).await;
                    }
                    return Err(EnsureError::Busy(busy));
                }
            }
        }

        while !residents.is_empty() {
            // Re-measure before every decision: eviction frees what it frees.
            let (vram_total, vram_used) = accelerator_vram(hardware).await;
            if vram_total == 0 || self.can_fit(vram_total, vram_used, model_mem) {
                break;
            }
            let resident = residents.remove(0);
            if self.has_active_requests(node_id, &resident) || self.is_model_pinned(node_id, &resident) {
                continue; // never touched; the pre-check made sure the idle ones suffice
            }
            self.unload_verified(node_id, &resident, lms).await?;
            evicted.push(resident);
        }

        let (vram_total, vram_used) = accelerator_vram(hardware).await;
        if vram_total > 0 && !self.can_fit(vram_total, vram_used, model_mem) {
            if let Some(arg) = self.spill_arg(hardware, model_mem).await {
                self.check_vram_floor(vram_total, vram_used)?;
                return self.finish_load(node_id, target, &arg, lms, evicted).await;
            }
            return Err(EnsureError::DoesNotFit {
                required: model_mem.saturating_add(self.config.safety_margin_bytes),
                available: vram_total.saturating_sub(vram_used),
            });
        }

        self.check_vram_floor(vram_total, vram_used)?;
        self.finish_load(node_id, target, "max", lms, evicted).await
    }

    async fn spill_arg(&self, hardware: &dyn HardwareAdapter, model_mem: u64) -> Option<String> {
        let snapshot = hardware.snapshot().await;
        let (total, used) = freest_gpu(&snapshot);
        if total == 0 {
            return None;
        }
        let budget = total.saturating_sub(used).saturating_sub(self.safety_margin());
        let overflow = model_mem.saturating_sub(budget);
        if host_room(&snapshot, self.ram_reserve()).is_some_and(|room| room >= overflow) {
            Some(crate::orchestrator::gpu::GpuScheduler::gpu_offload_arg(budget, model_mem))
        } else {
            None
        }
    }

    async fn finish_load(&self, node_id: NodeId, target: &str, gpu: &str, lms: &dyn LmsAdapter, evicted: Vec<String>) -> Result<EnsureOutcome, EnsureError> {
        let load_fut = lms.load_model(target, Some(gpu));
        match tokio::time::timeout(Duration::from_secs(self.config.load_timeout_secs.max(1)), load_fut).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => return Err(LmsError::TimedOut.into()),
        }
        if !lms.is_loaded(target).await.unwrap_or(false) {
            return Err(LmsError::LoadFailed(format!("{target} not available after load")).into());
        }
        self.record_swap(node_id);
        info!(model = %target, gpu, evicted = ?evicted, "model loaded");
        Ok(EnsureOutcome::Loaded { evicted })
    }

    /// Unload `model` from this node. Refused while it is serving requests.
    pub async fn unload_model(
        &self,
        node_id: NodeId,
        model: &str,
        lms: &dyn LmsAdapter,
    ) -> Result<(), EnsureError> {
        let lock = self.node_lock(node_id);
        let _lock = lock.lock().await;
        self.unload_verified(node_id, model, lms).await
    }

    async fn unload_verified(&self, node_id: NodeId, model: &str, lms: &dyn LmsAdapter) -> Result<(), EnsureError> {
        if self.has_active_requests(node_id, model) {
            return Err(EnsureError::Busy(model.to_string()));
        }
        let unload_fut = lms.unload_model(model);
        match tokio::time::timeout(Duration::from_secs(self.config.unload_timeout_secs.max(1)), unload_fut).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(LmsError::UnloadFailed(format!("{model}: {e}")).into()),
            Err(_) => return Err(LmsError::TimedOut.into()),
        }
        if lms.is_loaded(model).await.unwrap_or(false) {
            return Err(LmsError::UnloadFailed(format!("{model} still reported loaded")).into());
        }
        info!(node = %node_id, model, "model unloaded");
        Ok(())
    }
}

/// (total, used) of the coolest card with the most free bytes. Cards are not summed.
async fn accelerator_vram(hardware: &dyn HardwareAdapter) -> (u64, u64) {
    freest_gpu(&hardware.snapshot().await)
}

fn freest_gpu(snapshot: &crate::hardware::traits::HardwareSnapshot) -> (u64, u64) {
    let Some(gpu) = snapshot.gpus.iter().max_by_key(|gpu| {
        gpu.vram_total_bytes.unwrap_or(0).saturating_sub(gpu.vram_used_bytes.unwrap_or(0))
    }) else {
        return (0, 0);
    };
    (gpu.vram_total_bytes.unwrap_or(0), gpu.vram_used_bytes.unwrap_or(0))
}

fn host_room(snapshot: &crate::hardware::traits::HardwareSnapshot, reserve: u64) -> Option<u64> {
    let available = snapshot.ram_available_bytes.or_else(|| match (snapshot.ram_total_bytes, snapshot.ram_used_bytes) {
        (Some(total), Some(used)) => Some(total.saturating_sub(used)),
        _ => None,
    })?;
    Some(available.saturating_sub(reserve))
}

impl Default for VramBroker {
    fn default() -> Self {
        Self::new(Default::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::traits::{GpuInfo, GpuVendor, HardwareSnapshot};
    use crate::lms::{LmsResult, MockLmsAdapter};
    use async_trait::async_trait;
    use std::sync::atomic::AtomicU64;

    /// Reports a fixed GPU, optionally driven by a shared used-bytes counter.
    struct FixedGpu {
        total: u64,
        used: Arc<AtomicU64>,
        available: Option<u64>,
    }

    #[async_trait]
    impl HardwareAdapter for FixedGpu {
        async fn snapshot(&self) -> HardwareSnapshot {
            HardwareSnapshot {
                gpus: vec![GpuInfo {
                    index: 0,
                    vendor: GpuVendor::Nvidia,
                    name: Some("test".into()),
                    vram_total_bytes: Some(self.total),
                    vram_used_bytes: Some(self.used.load(Ordering::SeqCst)),
                    ..Default::default()
                }],
                ram_available_bytes: self.available,
                ..Default::default()
            }
        }
        fn name(&self) -> &'static str {
            "fixed"
        }
    }

    fn mock_with(sizes: &[(&str, u64)], loaded: &[&str]) -> MockLmsAdapter {
        let mock = MockLmsAdapter::default();
        for (id, size) in sizes {
            mock.sizes.write().unwrap().insert(id.to_string(), *size);
        }
        *mock.loaded.write().unwrap() = loaded.iter().map(|s| s.to_string()).collect();
        mock
    }

    const GB: u64 = 1024 * 1024 * 1024;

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
    async fn active_request_tracking() {
        let b = VramBroker::new(Default::default());
        let id = NodeId::from_bytes([7u8; 32]);
        b.record_active_request(id, "model-a".into());
        b.record_active_request(id, "model-a".into());
        assert_eq!(b.active_request_count(id, "model-a"), 2);
        assert_eq!(b.active_requests_on(id), vec![("model-a".to_string(), 2)]);
        b.release_active_request(id, "model-a");
        b.release_active_request(id, "model-a");
        assert!(!b.has_active_requests(id, "model-a"));
    }

    #[tokio::test]
    async fn unload_refused_while_model_is_serving() {
        let b = VramBroker::new(Default::default());
        let lms = mock_with(&[], &["model-a"]);
        let id = NodeId::from_bytes([8u8; 32]);
        b.record_active_request(id, "model-a".into());
        let res = b.unload_model(id, "model-a", &lms).await;
        assert_eq!(res, Err(EnsureError::Busy("model-a".into())));
        assert!(lms.loaded.read().unwrap().contains(&"model-a".to_string()));
    }

    #[tokio::test]
    async fn unload_idle_model_succeeds() {
        let b = VramBroker::new(Default::default());
        let lms = mock_with(&[], &["model-a"]);
        let id = NodeId::from_bytes([8u8; 32]);
        b.unload_model(id, "model-a", &lms).await.unwrap();
        assert!(lms.loaded.read().unwrap().is_empty());
    }

    #[tokio::test]
    async fn already_loaded_needs_no_work() {
        let b = VramBroker::new(Default::default());
        let lms = mock_with(&[("model-b", 4 * GB)], &["model-b"]);
        let hw = FixedGpu { available: None, total: 8 * GB, used: Arc::new(AtomicU64::new(4 * GB)) };
        let id = NodeId::from_bytes([8u8; 32]);
        let out = b.ensure_model(id, "model-b", &lms, &hw).await;
        assert_eq!(out, Ok(EnsureOutcome::AlreadyLoaded));
    }

    #[tokio::test]
    async fn loads_when_it_fits_without_eviction() {
        let b = VramBroker::new(VramConfig { safety_margin_bytes: GB, ..Default::default() });
        let lms = mock_with(&[("model-b", 3 * GB)], &["model-a"]);
        let hw = FixedGpu { available: None, total: 8 * GB, used: Arc::new(AtomicU64::new(2 * GB)) };
        let id = NodeId::from_bytes([8u8; 32]);
        let out = b.ensure_model(id, "model-b", &lms, &hw).await;
        assert_eq!(out, Ok(EnsureOutcome::Loaded { evicted: vec![] }));
        // The idle resident was left alone because everything fit.
        assert_eq!(*lms.loaded.read().unwrap(), vec!["model-a".to_string(), "model-b".to_string()]);
    }

    #[tokio::test]
    async fn evicts_idle_resident_when_needed() {
        let b = VramBroker::new(VramConfig { safety_margin_bytes: GB, ..Default::default() });
        // 8G total, 4G held by model-a. model-b (4G) + 1G margin cannot fit
        // beside it, so the idle model-a has to go first.
        let inner = mock_with(&[("model-a", 4 * GB), ("model-b", 4 * GB)], &["model-a"]);
        let used = Arc::new(AtomicU64::new(4 * GB));
        let hw = FixedGpu { available: None, total: 8 * GB, used: Arc::clone(&used) };
        let lms = EvictingMock { inner, used: Arc::clone(&used) };
        let id = NodeId::from_bytes([8u8; 32]);
        let out = b.ensure_model(id, "model-b", &lms, &hw).await;
        assert_eq!(out, Ok(EnsureOutcome::Loaded { evicted: vec!["model-a".to_string()] }));
        assert_eq!(*lms.inner.loaded.read().unwrap(), vec!["model-b".to_string()]);
    }

    /// Delegates to `MockLmsAdapter` and frees the GPU when a model unloads.
    struct EvictingMock {
        inner: MockLmsAdapter,
        used: Arc<AtomicU64>,
    }

    #[async_trait]
    impl LmsAdapter for EvictingMock {
        async fn is_installed(&self) -> bool { self.inner.is_installed().await }
        async fn status(&self) -> LmsResult<crate::lms::LmsStatus> { self.inner.status().await }
        async fn list_models(&self) -> LmsResult<Vec<crate::lms::LmsModel>> { self.inner.list_models().await }
        async fn load_model(&self, identifier: &str, gpu_allocation: Option<&str>) -> LmsResult<()> {
            self.inner.load_model(identifier, gpu_allocation).await
        }
        async fn unload_model(&self, identifier: &str) -> LmsResult<()> {
            self.inner.unload_model(identifier).await?;
            self.used.store(0, Ordering::SeqCst);
            Ok(())
        }
        async fn is_loaded(&self, identifier: &str) -> LmsResult<bool> { self.inner.is_loaded(identifier).await }
        async fn capabilities(&self) -> LmsResult<crate::lms::BackendCapabilities> { self.inner.capabilities().await }
        async fn estimate_model_memory(&self, identifier: &str) -> LmsResult<Option<u64>> { self.inner.estimate_model_memory(identifier).await }
    }

    #[tokio::test]
    async fn refuses_to_evict_a_busy_resident() {
        let b = VramBroker::new(VramConfig { safety_margin_bytes: GB, ..Default::default() });
        let lms = mock_with(&[("model-a", 4 * GB), ("model-b", 4 * GB)], &["model-a"]);
        let hw = FixedGpu { available: None, total: 8 * GB, used: Arc::new(AtomicU64::new(4 * GB)) };
        let id = NodeId::from_bytes([8u8; 32]);
        b.record_active_request(id, "model-a".into());
        let out = b.ensure_model(id, "model-b", &lms, &hw).await;
        assert_eq!(out, Err(EnsureError::Busy("model-a".into())));
        assert_eq!(*lms.loaded.read().unwrap(), vec!["model-a".to_string()]);
    }

    #[tokio::test]
    async fn a_busy_resident_stays_and_the_new_model_spills_when_ram_is_measured() {
        let b = VramBroker::new(VramConfig { safety_margin_bytes: GB, ram_reserve_bytes: GB, ..Default::default() });
        let lms = mock_with(&[("model-a", 4 * GB), ("model-b", 4 * GB)], &["model-a"]);
        let hw = FixedGpu { available: Some(16 * GB), total: 8 * GB, used: Arc::new(AtomicU64::new(4 * GB)) };
        let id = NodeId::from_bytes([8u8; 32]);
        b.record_active_request(id, "model-a".into());
        let out = b.ensure_model(id, "model-b", &lms, &hw).await;
        assert_eq!(out, Ok(EnsureOutcome::Loaded { evicted: vec![] }));
        let loaded = lms.loaded.read().unwrap().clone();
        assert!(loaded.contains(&"model-a".to_string()));
        assert!(loaded.contains(&"model-b".to_string()));
        assert_ne!(lms.last_gpu.lock().unwrap().clone().unwrap_or_default(), "max");
    }

    #[tokio::test]
    async fn refuses_when_it_cannot_fit() {
        let b = VramBroker::new(VramConfig { safety_margin_bytes: GB, ..Default::default() });
        // Fits on an empty GPU, but something else holds half of it and there
        // is no resident model to evict.
        let lms = mock_with(&[("model-b", 4 * GB)], &[]);
        let hw = FixedGpu { available: None, total: 8 * GB, used: Arc::new(AtomicU64::new(4 * GB)) };
        let id = NodeId::from_bytes([8u8; 32]);
        let out = b.ensure_model(id, "model-b", &lms, &hw).await;
        assert_eq!(out, Err(EnsureError::DoesNotFit { required: 5 * GB, available: 4 * GB }));
        assert!(lms.loaded.read().unwrap().is_empty());
    }

    #[tokio::test]
    async fn refuses_before_evicting_when_idle_residents_cannot_free_enough() {
        let b = VramBroker::new(VramConfig { safety_margin_bytes: GB, ..Default::default() });
        // 8G GPU, 1.5G free. model-c (4G + 1G margin) needs 5G: evicting the
        // idle 2G model-a is not enough, and model-b is busy anyway.
        let lms = mock_with(&[("model-a", 2 * GB), ("model-b", 4 * GB), ("model-c", 4 * GB)], &["model-a", "model-b"]);
        let hw = FixedGpu { available: None, total: 8 * GB, used: Arc::new(AtomicU64::new(6500 * 1024 * 1024)) };
        let id = NodeId::from_bytes([8u8; 32]);
        b.record_active_request(id, "model-b".into());
        let out = b.ensure_model(id, "model-c", &lms, &hw).await;
        assert_eq!(out, Err(EnsureError::Busy("model-b".into())));
        // Nothing was evicted, including the idle resident.
        assert_eq!(*lms.loaded.read().unwrap(), vec!["model-a".to_string(), "model-b".to_string()]);
    }

    #[tokio::test]
    async fn oversized_model_is_refused_without_evicting() {
        let b = VramBroker::new(VramConfig { safety_margin_bytes: GB, ..Default::default() });
        // 12G model, 8G GPU, with an idle resident that a naive loop would evict.
        let lms = mock_with(&[("model-a", 4 * GB), ("model-b", 12 * GB)], &["model-a"]);
        let hw = FixedGpu { available: None, total: 8 * GB, used: Arc::new(AtomicU64::new(4 * GB)) };
        let id = NodeId::from_bytes([8u8; 32]);
        let out = b.ensure_model(id, "model-b", &lms, &hw).await;
        assert_eq!(out, Err(EnsureError::TooLargeForNode { required: 13 * GB, total: 8 * GB }));
        assert_eq!(*lms.loaded.read().unwrap(), vec!["model-a".to_string()]);
    }

    #[tokio::test]
    async fn oversized_model_spills_to_measured_ram_without_evicting() {
        let b = VramBroker::new(VramConfig { safety_margin_bytes: GB, ram_reserve_bytes: GB, ..Default::default() });
        let lms = mock_with(&[("model-a", 4 * GB), ("model-b", 12 * GB)], &["model-a"]);
        let hw = FixedGpu { available: Some(24 * GB), total: 8 * GB, used: Arc::new(AtomicU64::new(4 * GB)) };
        let id = NodeId::from_bytes([8u8; 32]);
        let out = b.ensure_model(id, "model-b", &lms, &hw).await;
        assert_eq!(out, Ok(EnsureOutcome::Loaded { evicted: vec![] }));
        let loaded = lms.loaded.read().unwrap().clone();
        assert!(loaded.contains(&"model-a".to_string()));
        assert!(loaded.contains(&"model-b".to_string()));
        let gpu = lms.last_gpu.lock().unwrap().clone().unwrap_or_default();
        assert_ne!(gpu, "max");
        assert_ne!(gpu, "");
    }

    #[tokio::test]
    async fn refuses_to_load_without_a_size_estimate() {
        let b = VramBroker::new(Default::default());
        let lms = mock_with(&[], &[]);
        let hw = FixedGpu { available: None, total: 8 * GB, used: Arc::new(AtomicU64::new(0)) };
        let id = NodeId::from_bytes([8u8; 32]);
        let out = b.ensure_model(id, "model-b", &lms, &hw).await;
        assert_eq!(out, Err(EnsureError::UnknownSize("model-b".into())));
    }

    #[tokio::test]
    async fn loads_without_gpu_ignoring_vram() {
        let b = VramBroker::new(VramConfig { safety_margin_bytes: GB, ..Default::default() });
        let lms = mock_with(&[("model-b", 500 * GB)], &[]);
        let no_gpu = FixedGpu { available: None, total: 0, used: Arc::new(AtomicU64::new(0)) };
        let id = NodeId::from_bytes([8u8; 32]);
        let out = b.ensure_model(id, "model-b", &lms, &no_gpu).await;
        assert_eq!(out, Ok(EnsureOutcome::Loaded { evicted: vec![] }));
    }

    #[tokio::test]
    async fn locked_node_refuses_model_swap_and_pinned_model_is_protected() {
        let b = VramBroker::new(VramConfig {
            safety_margin_bytes: GB,
            model_swap_cooldown_secs: 0,
            ..Default::default()
        });
        let id = NodeId::from_bytes([9u8; 32]);
        let lms = mock_with(&[("model-a", 4 * GB), ("model-b", 4 * GB)], &["model-a"]);
        let hw = FixedGpu { available: None, total: 8 * GB, used: Arc::new(AtomicU64::new(4 * GB)) };

        // Lock node: already loaded model succeeds, swapping to model-b is refused.
        b.set_node_locked(id, true);
        assert_eq!(b.ensure_model(id, "model-a", &lms, &hw).await, Ok(EnsureOutcome::AlreadyLoaded));
        assert_eq!(
            b.ensure_model(id, "model-b", &lms, &hw).await,
            Err(EnsureError::ModelLocked("model-a".into()))
        );

        // Unlock node, but pin model-a: eviction of model-a is refused.
        b.set_node_locked(id, false);
        b.set_pinned_models(id, vec!["model-a".into()]);
        assert_eq!(
            b.ensure_model(id, "model-b", &lms, &hw).await,
            Err(EnsureError::ModelLocked("model-a".into()))
        );
    }

    #[tokio::test]
    async fn reload_cooldown_blocks_rapid_alternating_swaps() {
        let b = VramBroker::new(VramConfig {
            safety_margin_bytes: GB,
            model_swap_cooldown_secs: 120,
            ..Default::default()
        });
        let id = NodeId::from_bytes([10u8; 32]);
        let inner = mock_with(&[("model-a", 3 * GB), ("model-b", 3 * GB)], &[]);
        let used = Arc::new(AtomicU64::new(0));
        let hw = FixedGpu { available: None, total: 12 * GB, used: Arc::clone(&used) };
        let lms = EvictingMock { inner, used };

        assert_eq!(
            b.ensure_model(id, "model-a", &lms, &hw).await,
            Ok(EnsureOutcome::Loaded { evicted: vec![] })
        );
        // Immediate swap to model-b is blocked by 120s cooldown.
        match b.ensure_model(id, "model-b", &lms, &hw).await {
            Err(EnsureError::CooldownActive { remaining_secs }) => assert!(remaining_secs > 0),
            other => panic!("expected CooldownActive, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn active_request_guard_decrements_on_drop_and_panic() {
        let b = Arc::new(VramBroker::new(Default::default()));
        let id = NodeId::from_bytes([11u8; 32]);
        {
            let _g1 = b.acquire_request_guard(id, "model-a".into());
            let _g2 = b.acquire_request_guard(id, "model-a".into());
            assert_eq!(b.in_flight_count(id), 2);
        }
        assert_eq!(b.in_flight_count(id), 0);

        let b2 = Arc::clone(&b);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = b2.acquire_request_guard(id, "model-a".into());
            assert_eq!(b2.in_flight_count(id), 1);
            panic!("simulated stream panic");
        }));
        assert!(res.is_err());
        assert_eq!(b.in_flight_count(id), 0);
    }

    #[tokio::test]
    async fn vram_floor_blocks_load_atomically() {
        let b = VramBroker::new(VramConfig {
            safety_margin_bytes: 256 * 1024 * 1024,
            model_swap_cooldown_secs: 0,
            ..Default::default()
        });
        b.set_vram_floor(15.0, 1536);
        let id = NodeId::from_bytes([12u8; 32]);
        // 8 GiB total, 7 GiB used -> 1024 MiB free < 1536 MiB required floor.
        let lms = mock_with(&[("model-small", 512 * 1024 * 1024)], &[]);
        let hw = FixedGpu {
            available: None,
            total: 8 * GB,
            used: Arc::new(AtomicU64::new(7 * GB)),
        };
        let err = b.ensure_model(id, "model-small", &lms, &hw).await.unwrap_err();
        assert_eq!(
            err,
            EnsureError::VramFloorBreached {
                free_mb: 1024,
                required_floor_mb: 1536
            }
        );
    }

    #[tokio::test]
    async fn locked_node_cannot_be_overridden_even_with_ram_spill() {
        let b = VramBroker::new(VramConfig {
            safety_margin_bytes: GB,
            ram_reserve_bytes: GB,
            model_swap_cooldown_secs: 0,
            ..Default::default()
        });
        let id = NodeId::from_bytes([13u8; 32]);
        let lms = mock_with(&[("model-a", 4 * GB), ("model-huge", 12 * GB)], &["model-a"]);
        let hw = FixedGpu {
            available: Some(32 * GB),
            total: 8 * GB,
            used: Arc::new(AtomicU64::new(4 * GB)),
        };
        b.set_node_locked(id, true);
        let err = b.ensure_model(id, "model-huge", &lms, &hw).await.unwrap_err();
        assert_eq!(err, EnsureError::ModelLocked("model-a".into()));
    }
}
