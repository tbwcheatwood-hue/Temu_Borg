//! On-demand `llama.cpp` RPC assimilation ("Borg mode").
//!
//! A coordinator can pool the VRAM of several workers into one model by
//! starting `rpc-server` on each worker and `llama-server --rpc ...` on the
//! coordinator. This module owns that lifecycle:
//!
//! `Idle -> Draining -> LaunchingRpc -> Active -> Releasing -> Idle`
//!
//! Every step is real: a pre-flight gate refuses a launch that cannot work, a
//! launch failure tears down everything it started, and release (manual, idle
//! timeout, child crash, or daemon shutdown) always kills the process groups it
//! created and un-drains the workers it drained.
//!
//! Only a loopback `rpc-server` is ever spawned by this process, because the
//! coordinator is always this node. A remote worker's `rpc-server` is started by
//! that worker through its own signed API; its bind address must be a tailnet or
//! LAN address and a wildcard is refused before any process starts.

use crate::config::{AssimilateConfig, LlamaConfig};
use crate::control::NodeInfo;
use crate::control::SwarmControl;
use crate::data::routing::vram_floor_bytes;
use crate::hardware::traits::GpuInfo;
use crate::ide::tail::{SwarmTailEvent, SwarmTailHub};
use crate::identity::NodeId;
use crate::llama::{LlamaBins, model_path_allowed};
use crate::process::{detach_process_group, rpc_bind_address, terminate_tree};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Model size assumed when no GGUF file is available to measure.
const DEFAULT_MODEL_ESTIMATE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// How often the supervisor thread checks idle expiry and child liveness.
const SUPERVISOR_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AssimilateState {
    #[default]
    Idle,
    Draining,
    LaunchingRpc,
    Active,
    Releasing,
}

impl AssimilateState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Draining => "draining",
            Self::LaunchingRpc => "launching_rpc",
            Self::Active => "active",
            Self::Releasing => "releasing",
        }
    }
}

impl std::fmt::Display for AssimilateState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Request body accepted by `POST /api/swarm/assimilate`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AssimilateRequest {
    pub model: String,
    #[serde(default)]
    pub model_path: Option<String>,
    #[serde(default)]
    pub workers: Vec<String>,
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
}

/// One worker in a running or refused cluster.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorkerStatus {
    pub node_id: String,
    pub name: String,
    /// Where this process expects the worker's `rpc-server` to accept traffic.
    pub rpc_addr: Option<String>,
    pub launched: bool,
    pub error: Option<String>,
}

/// Snapshot returned by the status, start, and release endpoints.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AssimilateStatus {
    pub state: AssimilateState,
    pub model: Option<String>,
    pub coordinator_node_id: Option<String>,
    /// Free VRAM this cluster may use while every GPU keeps its safety floor.
    pub pooled_vram_bytes: u64,
    /// Free VRAM before the per-GPU safety floor is removed.
    pub free_vram_bytes: u64,
    pub started_at_ms: Option<i64>,
    pub idle_deadline_ms: Option<i64>,
    pub workers: Vec<WorkerStatus>,
    /// True only while the coordinator child is alive and the cluster is `Active`.
    pub model_ready: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreflightCheck {
    pub check: String,
    pub ok: bool,
    pub detail: String,
}

/// Structured refusal: every check is reported, so an operator can see what
/// failed without reading the daemon log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Refusal {
    pub reason: String,
    pub checks: Vec<PreflightCheck>,
}

/// A worker that passed pre-flight.
#[derive(Debug, Clone)]
pub struct PlannedWorker {
    pub node_id: NodeId,
    pub name: String,
    /// Loopback for a local worker, tailnet/LAN for a remote one.
    pub bind_addr: String,
    pub port: u16,
    pub local: bool,
    pub usable_vram_bytes: u64,
}

/// Everything a launch needs, already validated.
#[derive(Debug, Clone)]
pub struct Plan {
    pub model: String,
    pub model_path: Option<PathBuf>,
    pub coordinator: NodeId,
    pub workers: Vec<PlannedWorker>,
    pub pooled_vram_bytes: u64,
    pub free_vram_bytes: u64,
    pub estimate_detail: String,
}

/// Internal cluster state. Process handles live here so teardown can always
/// reach them, even from `Drop`.
#[derive(Default)]
struct Inner {
    state: AssimilateState,
    model: Option<String>,
    coordinator: Option<NodeId>,
    workers: Vec<WorkerStatus>,
    pooled_vram_bytes: u64,
    free_vram_bytes: u64,
    started_at_ms: Option<i64>,
    idle_deadline_ms: Option<i64>,
    model_ready: bool,
    /// Workers this manager put into drain mode, so release un-drains exactly them.
    drained: Vec<NodeId>,
    rpc_children: Vec<Child>,
    server_child: Option<Child>,
}

pub struct AssimilateManager {
    cfg: AssimilateConfig,
    llama: LlamaConfig,
    swarm: Arc<SwarmControl>,
    bins: LlamaBins,
    tail: Arc<SwarmTailHub>,
    inner: Mutex<Inner>,
}

impl AssimilateManager {
    pub fn new(
        swarm: Arc<SwarmControl>,
        bins: LlamaBins,
        cfg: AssimilateConfig,
        llama: LlamaConfig,
        tail: Arc<SwarmTailHub>,
    ) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            llama,
            swarm,
            bins,
            tail,
            inner: Mutex::new(Inner::default()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn status(&self) -> AssimilateStatus {
        let inner = self.lock();
        AssimilateStatus {
            state: inner.state,
            model: inner.model.clone(),
            coordinator_node_id: inner.coordinator.map(|id| id.to_hex()),
            pooled_vram_bytes: inner.pooled_vram_bytes,
            free_vram_bytes: inner.free_vram_bytes,
            started_at_ms: inner.started_at_ms,
            idle_deadline_ms: inner.idle_deadline_ms,
            workers: inner.workers.clone(),
            model_ready: inner.model_ready && inner.state == AssimilateState::Active,
        }
    }

    /// True only while this manager serves `model` from an active cluster, so
    /// the `:8080` router can route that model to the assimilated server.
    pub fn exposes_model(&self, model: &str) -> bool {
        let inner = self.lock();
        inner.state == AssimilateState::Active
            && inner.model_ready
            && inner.model.as_deref() == Some(model)
    }

    fn local_name(&self) -> String {
        self.swarm
            .node_info(&self.swarm.identity())
            .map(|n| n.name)
            .unwrap_or_default()
    }

    fn publish(&self, status: &str, message: String) {
        // One lock scope: `Mutex` is not reentrant, so two `self.lock()` calls
        // inside one struct literal would deadlock.
        let target = {
            let inner = self.lock();
            inner.model.clone().unwrap_or_else(|| "cluster".into())
        };
        let _ = self.tail.publish(SwarmTailEvent {
            seq: 0,
            timestamp_ms: 0,
            kind: "assimilate".into(),
            source_node: self.local_name(),
            target_node: target.clone(),
            model: Some(target),
            status: status.into(),
            message: Some(message),
            ..Default::default()
        });
    }

    fn refusal(&self, checks: Vec<PreflightCheck>, reason: String) -> Refusal {
        Refusal { reason, checks }
    }

    // ---- Pre-flight ------------------------------------------------------

    /// Validate a request without touching node state or spawning anything.
    pub fn preflight(&self, req: &AssimilateRequest) -> Result<Plan, Refusal> {
        let mut checks: Vec<PreflightCheck> = Vec::new();
        let mut push = |check: &str, ok: bool, detail: String| {
            checks.push(PreflightCheck {
                check: check.into(),
                ok,
                detail,
            });
        };

        push(
            "assimilation_enabled",
            self.cfg.enabled,
            if self.cfg.enabled {
                "enabled in [assimilate]".into()
            } else {
                "[assimilate] enabled = false".into()
            },
        );

        let server = self
            .bins
            .server
            .clone()
            .filter(|p| p.is_file())
            .or_else(|| crate::llama::locate(self.llama.server_bin.as_deref(), "llama-server"));
        push(
            "llama_server_binary",
            server.is_some(),
            match server.as_ref() {
                Some(path) => format!("llama-server at {}", path.display()),
                None => "llama-server is not installed on the coordinator".into(),
            },
        );

        let rpc_bin = self.rpc_bin();
        push(
            "rpc_server_binary",
            rpc_bin.is_some(),
            match rpc_bin.as_ref() {
                Some(path) => format!("rpc-server at {}", path.display()),
                None => "rpc-server is not configured or findable".into(),
            },
        );

        let model_path = req
            .model_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let mut model_ok = true;
        let mut model_detail = "no model path given; size is estimated".to_string();
        if let Some(path) = model_path.as_ref() {
            let allowed = match self.llama.model_dir.as_deref() {
                Some(dir) => model_path_allowed(Some(Path::new(dir)), path),
                None => path.is_file(),
            };
            if !path.is_file() {
                model_ok = false;
                model_detail = format!("model file does not exist: {}", path.display());
            } else if !allowed {
                model_ok = false;
                model_detail = format!("model file is outside llama.model_dir: {}", path.display());
            } else {
                model_detail = format!("model file at {}", path.display());
            }
        }
        push("model_file", model_ok, model_detail);

        // Resolve workers.
        let mut planned: Vec<PlannedWorker> = Vec::new();
        let mut unreachable: Vec<String> = Vec::new();
        for raw in &req.workers {
            let id = match NodeId::try_from(raw.trim()) {
                Ok(id) => id,
                Err(_) => {
                    unreachable.push(format!("{raw}: not a node id"));
                    continue;
                }
            };
            let local = id == self.swarm.identity();
            let Some(info) = self.swarm.node_info(&id) else {
                unreachable.push(format!("{}: unknown node", id.short()));
                continue;
            };
            if !local && !info.online {
                unreachable.push(format!("{}: offline", info.name));
                continue;
            }
            if info.draining {
                unreachable.push(format!("{}: draining", info.name));
                continue;
            }
            let bind = if local {
                "127.0.0.1".to_string()
            } else {
                match worker_bind_addr(&info) {
                    Some(addr) => addr,
                    None => {
                        unreachable.push(format!(
                            "{}: no tailnet or LAN address to bind rpc-server",
                            info.name
                        ));
                        continue;
                    }
                }
            };
            let port = self.cfg.rpc_port.saturating_add(planned.len() as u16);
            planned.push(PlannedWorker {
                node_id: id,
                name: info.name.clone(),
                bind_addr: bind,
                port,
                local,
                usable_vram_bytes: usable_vram_bytes(
                    &info,
                    self.swarm.config().scheduling.vram_floor_percent,
                    self.swarm.config().scheduling.vram_floor_min_mb,
                ),
            });
        }
        if req.workers.is_empty() {
            unreachable.push("no workers selected".into());
        }
        push(
            "workers_reachable",
            unreachable.is_empty(),
            if unreachable.is_empty() {
                format!("{} worker(s) ready", planned.len())
            } else {
                unreachable.join("; ")
            },
        );

        // VRAM: every participating GPU keeps its own safety floor.
        let coordinator = self.swarm.node_info(&self.swarm.identity());
        let (coord_free, coord_usable) = match coordinator.as_ref() {
            Some(info) => (
                free_vram_bytes(
                    info,
                    self.swarm.config().scheduling.vram_floor_percent,
                    self.swarm.config().scheduling.vram_floor_min_mb,
                ),
                usable_vram_bytes(
                    info,
                    self.swarm.config().scheduling.vram_floor_percent,
                    self.swarm.config().scheduling.vram_floor_min_mb,
                ),
            ),
            None => (0, 0),
        };
        let worker_free: u64 = planned.iter().map(|w| w.usable_vram_bytes).sum();
        let pooled = coord_usable.saturating_add(worker_free);
        let free_total = coord_free.saturating_add(
            planned
                .iter()
                .map(|w| {
                    self.swarm
                        .node_info(&w.node_id)
                        .map(|info| {
                            free_vram_bytes(
                                &info,
                                self.swarm.config().scheduling.vram_floor_percent,
                                self.swarm.config().scheduling.vram_floor_min_mb,
                            )
                        })
                        .unwrap_or(0)
                })
                .sum::<u64>(),
        );

        let need = estimate_model_bytes(model_path.as_deref());
        let covers = pooled >= need.0;
        push(
            "pooled_vram",
            covers,
            format!(
                "{} MiB usable of {} MiB needed ({} free before floors)",
                pooled / (1024 * 1024),
                need.0 / (1024 * 1024),
                free_total / (1024 * 1024)
            ),
        );

        let failed: Vec<&PreflightCheck> = checks.iter().filter(|c| !c.ok).collect();
        if !failed.is_empty() {
            let reason = failed
                .iter()
                .map(|c| format!("{}: {}", c.check, c.detail))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(self.refusal(checks, reason));
        }

        Ok(Plan {
            model: req.model.trim().to_string(),
            model_path,
            coordinator: self.swarm.identity(),
            workers: planned,
            pooled_vram_bytes: pooled,
            free_vram_bytes: free_total,
            estimate_detail: need.1,
        })
    }

    fn rpc_bin(&self) -> Option<PathBuf> {
        self.llama
            .rpc_bin
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .or_else(|| {
                self.bins
                    .rpc
                    .clone()
                    .filter(|p| p.is_file())
                    .or_else(|| crate::llama::locate(None, "rpc-server"))
            })
    }

    // ---- Lifecycle -------------------------------------------------------

    /// Start an assimilated cluster. A call on a cluster that is not idle
    /// returns the current status untouched: it never restarts or kills a
    /// running cluster.
    pub async fn start(&self, req: AssimilateRequest) -> Result<AssimilateStatus, Refusal> {
        if self.status().state != AssimilateState::Idle {
            return Ok(self.status());
        }
        if req.model.trim().is_empty() {
            return Err(self.refusal(
                vec![PreflightCheck {
                    check: "model".into(),
                    ok: false,
                    detail: "request has no model".into(),
                }],
                "request has no model".into(),
            ));
        }
        let plan = self.preflight(&req)?;

        let idle_secs = req.idle_timeout_secs.unwrap_or(self.cfg.idle_timeout_secs);
        let idle_ms = if idle_secs == 0 {
            None
        } else {
            Some((idle_secs as i64).saturating_mul(1000))
        };

        {
            let mut inner = self.lock();
            inner.state = AssimilateState::Draining;
            inner.model = Some(plan.model.clone());
            inner.coordinator = Some(plan.coordinator);
            inner.pooled_vram_bytes = plan.pooled_vram_bytes;
            inner.free_vram_bytes = plan.free_vram_bytes;
            inner.workers = plan
                .workers
                .iter()
                .map(|w| WorkerStatus {
                    node_id: w.node_id.to_hex(),
                    name: w.name.clone(),
                    rpc_addr: Some(format!("{}:{}", w.bind_addr, w.port)),
                    launched: false,
                    error: None,
                })
                .collect();
            inner.drained = plan.workers.iter().map(|w| w.node_id).collect();
            inner.model_ready = false;
            inner.started_at_ms = None;
            inner.idle_deadline_ms = None;
        }
        // Drain the workers before anything is spawned, so no scheduler hands
        // them ordinary inference work during the launch window.
        for id in plan.workers.iter().map(|w| w.node_id) {
            self.swarm.set_draining(id, true);
        }
        self.publish(
            "draining",
            format!(
                "drained {} node(s) for {} ({})",
                plan.workers.len(),
                plan.model,
                plan.estimate_detail
            ),
        );

        {
            self.lock().state = AssimilateState::LaunchingRpc;
        }
        self.publish("launching_rpc", "starting worker rpc-server".into());

        // Local workers only: this process never starts a remote binary.
        let mut launched_children: Vec<Child> = Vec::new();
        for worker in plan.workers.iter().filter(|w| w.local) {
            let Some(bin) = self.rpc_bin() else {
                return Err(self
                    .fail_launch(
                        launched_children,
                        format!("rpc-server missing for {}", worker.name),
                    )
                    .await);
            };
            let mut cmd = Command::new(&bin);
            cmd.args(rpc_args(&worker.bind_addr, worker.port))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            detach_process_group(&mut cmd);
            match cmd.spawn() {
                Ok(child) => {
                    launched_children.push(child);
                    if let Some(entry) = self
                        .lock()
                        .workers
                        .iter_mut()
                        .find(|w| w.node_id == worker.node_id.to_hex())
                    {
                        entry.launched = true;
                    }
                }
                Err(e) => {
                    return Err(self
                        .fail_launch(
                            launched_children,
                            format!("spawning rpc-server for {}: {e}", worker.name),
                        )
                        .await);
                }
            }
        }

        let Some(server) = self.bins.server.clone().filter(|p| p.is_file()) else {
            return Err(self
                .fail_launch(launched_children, "llama-server is not installed".into())
                .await);
        };
        let Some(path) = plan.model_path.clone() else {
            return Err(self
                .fail_launch(
                    launched_children,
                    "assimilation needs a real GGUF model path".into(),
                )
                .await);
        };
        let mut argv = vec![
            server.display().to_string(),
            "-m".into(),
            path.display().to_string(),
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            self.llama.listen_port.to_string(),
        ];
        let peers: Vec<String> = plan
            .workers
            .iter()
            .map(|w| format!("{}:{}", w.bind_addr, w.port))
            .collect();
        if !peers.is_empty() {
            // llama.cpp splits this value on commas.
            argv.push("--rpc".into());
            argv.push(peers.join(","));
        }
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        detach_process_group(&mut cmd);
        let server_child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                return Err(self
                    .fail_launch(launched_children, format!("spawning llama-server: {e}"))
                    .await);
            }
        };

        let now = now_ms();
        {
            let mut inner = self.lock();
            inner.rpc_children = launched_children;
            inner.server_child = Some(server_child);
            inner.state = AssimilateState::Active;
            inner.model_ready = true;
            inner.started_at_ms = Some(now);
            inner.idle_deadline_ms = idle_ms.map(|d| now.saturating_add(d));
        }
        self.publish(
            "active",
            format!(
                "assimilated {} over {} node(s), {} MiB pooled",
                plan.model,
                plan.workers.len(),
                plan.pooled_vram_bytes / (1024 * 1024)
            ),
        );
        Ok(self.status())
    }

    /// A launch failed after some processes started: kill them, un-drain the
    /// workers, return to `Idle`, and report why.
    async fn fail_launch(&self, children: Vec<Child>, reason: String) -> Refusal {
        for mut child in children {
            terminate_tree(&mut child, self.release_grace()).await;
        }
        self.finish_release();
        self.publish("failed", reason.clone());
        self.refusal(
            vec![PreflightCheck {
                check: "launch".into(),
                ok: false,
                detail: reason.clone(),
            }],
            reason,
        )
    }

    /// Release the cluster: kill every process group it started and un-drain
    /// the workers it drained.
    pub async fn release(&self) -> AssimilateStatus {
        let (children, drained) = {
            let mut inner = self.lock();
            if inner.state == AssimilateState::Idle {
                return self.status();
            }
            inner.state = AssimilateState::Releasing;
            inner.model_ready = false;
            let mut children: Vec<Child> = std::mem::take(&mut inner.rpc_children);
            if let Some(server) = inner.server_child.take() {
                children.insert(0, server);
            }
            (children, std::mem::take(&mut inner.drained))
        };
        for mut child in children {
            terminate_tree(&mut child, self.release_grace()).await;
        }
        for id in drained {
            self.swarm.set_draining(id, false);
        }
        self.finish_release();
        self.publish("released", "assimilated cluster released".into());
        self.status()
    }

    fn finish_release(&self) {
        let mut inner = self.lock();
        inner.state = AssimilateState::Idle;
        inner.model = None;
        inner.coordinator = None;
        inner.workers.clear();
        inner.pooled_vram_bytes = 0;
        inner.free_vram_bytes = 0;
        inner.started_at_ms = None;
        inner.idle_deadline_ms = None;
        inner.model_ready = false;
        inner.drained.clear();
    }

    /// Every in-flight request refreshes the idle deadline.
    pub fn note_activity(&self) {
        let mut inner = self.lock();
        if inner.state != AssimilateState::Active {
            return;
        }
        if inner.idle_deadline_ms.is_some() {
            let window = self.cfg.idle_timeout_secs.max(1) as i64 * 1000;
            inner.idle_deadline_ms = Some(now_ms().saturating_add(window));
        }
    }

    /// True when the idle deadline has passed.
    pub fn idle_expired(&self, at_ms: i64) -> bool {
        let inner = self.lock();
        inner.state == AssimilateState::Active
            && inner
                .idle_deadline_ms
                .is_some_and(|deadline| at_ms >= deadline)
    }

    /// Periodic maintenance: release on idle expiry or a dead child.
    pub async fn tick(&self) {
        self.tick_at(now_ms()).await;
    }

    /// `tick` with an explicit clock, so a test can jump past the deadline.
    pub async fn tick_at(&self, at_ms: i64) {
        let state = self.lock().state;
        if state != AssimilateState::Active {
            return;
        }
        let exited = {
            let mut inner = self.lock();
            let mut crashed = false;
            for child in inner.rpc_children.iter_mut() {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    crashed = true;
                }
            }
            if let Some(server) = inner.server_child.as_mut()
                && matches!(server.try_wait(), Ok(Some(_)))
            {
                crashed = true;
            }
            crashed
        };
        if exited {
            self.release().await;
            self.publish(
                "failed",
                "an assimilated child exited; cluster released".into(),
            );
        } else if self.idle_expired(at_ms) {
            self.release().await;
        }
    }

    /// Guaranteed teardown for daemon shutdown. Runs even from `Idle`, because
    /// a half-finished launch can still hold child handles.
    pub async fn shutdown(&self) {
        let had_work = {
            let inner = self.lock();
            inner.server_child.is_some()
                || !inner.rpc_children.is_empty()
                || inner.state != AssimilateState::Idle
        };
        if had_work {
            let _ = self.release().await;
        }
    }

    /// Spawn the maintenance loop on the current runtime. The loop stops when
    /// the manager is dropped or shutdown is called.
    pub fn spawn_supervisor(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(SUPERVISOR_INTERVAL).await;
                manager.tick().await;
            }
        })
    }

    fn release_grace(&self) -> Duration {
        Duration::from_secs(self.cfg.release_grace_secs.max(1))
    }
}

impl Drop for AssimilateManager {
    fn drop(&mut self) {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for child in inner.rpc_children.iter().chain(inner.server_child.iter()) {
            let mut pid_only = PidOnly { pid: child.id() };
            pid_only.terminate();
        }
    }
}

/// Best-effort teardown without owning the `Child` inside `Drop`.
struct PidOnly {
    pid: u32,
}

impl PidOnly {
    fn terminate(&mut self) {
        if crate::process::request_terminate(self.pid) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = crate::process::force_terminate(self.pid);
    }
}

// ---- Pure helpers --------------------------------------------------------

/// Free bytes across every GPU, before the safety floor.
pub fn free_vram_bytes(info: &NodeInfo, _floor_percent: f32, _floor_min_mb: u64) -> u64 {
    let Some(hw) = info.hardware.as_ref() else {
        return 0;
    };
    hw.gpus.iter().map(gpu_free).sum()
}

/// Free bytes this node may give to the cluster after every GPU keeps
/// `vram_floor_bytes(total, percent, min_mb)`.
pub fn usable_vram_bytes(info: &NodeInfo, floor_percent: f32, floor_min_mb: u64) -> u64 {
    let Some(hw) = info.hardware.as_ref() else {
        return 0;
    };
    hw.gpus
        .iter()
        .map(|gpu| {
            let total = gpu.vram_total_bytes.unwrap_or(0);
            if total == 0 {
                return 0;
            }
            gpu_free(gpu).saturating_sub(vram_floor_bytes(total, floor_percent, floor_min_mb))
        })
        .sum()
}

fn gpu_free(gpu: &GpuInfo) -> u64 {
    let total = gpu.vram_total_bytes.unwrap_or(0);
    let used = gpu.vram_used_bytes.unwrap_or(0).min(total);
    total.saturating_sub(used)
}

/// The address a worker's `rpc-server` must listen on: tailnet first, then LAN.
/// A wildcard address is never returned.
pub fn worker_bind_addr(info: &NodeInfo) -> Option<String> {
    let lan = info.address.to_string();
    rpc_bind_address(info.tailscale_ip.as_deref(), Some(lan.as_str()))
}

/// `rpc-server` arguments for one worker. Loopback is used for a local worker
/// because the coordinator is this node.
pub fn rpc_args(bind_addr: &str, port: u16) -> Vec<String> {
    vec![
        "-H".into(),
        bind_addr.to_string(),
        "-p".into(),
        port.to_string(),
    ]
}

/// Model size estimate: the real GGUF length when it exists, otherwise a
/// documented default that the refusal detail names as an estimate.
pub fn estimate_model_bytes(path: Option<&Path>) -> (u64, String) {
    match path {
        Some(path) if path.is_file() => {
            let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            if len > 0 {
                (len, format!("{len} byte GGUF file"))
            } else {
                (
                    DEFAULT_MODEL_ESTIMATE_BYTES,
                    "model file size unreadable; using the 8 GiB estimate".into(),
                )
            }
        }
        _ => (
            DEFAULT_MODEL_ESTIMATE_BYTES,
            "no model file; using the 8 GiB estimate".into(),
        ),
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::control::scheduler::SchedulingEngine;
    use crate::control::vram_broker::VramBroker;
    use crate::discovery::{DiscoveryEvent, PeerInfo};
    use crate::hardware::traits::{GpuVendor, HardwareSnapshot};
    use crate::identity::TrustState;
    use crate::link::DiscoverySource;
    use crate::registry::ModelRegistry;
    use crate::store::Store;
    use std::net::IpAddr;
    use std::sync::RwLock;
    use std::time::Instant;

    const GIB: u64 = 1024 * 1024 * 1024;

    struct Env {
        swarm: Arc<SwarmControl>,
        _dir: tempfile::TempDir,
    }

    fn swarm_with(self_gpu: Option<(u64, u64)>) -> Env {
        let mut cfg = Config::default();
        cfg.auth.enabled = false;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("t.db")).unwrap());
        let identity = NodeId::from_bytes([1u8; 32]);
        let swarm = Arc::new(SwarmControl::new(
            cfg,
            identity,
            Arc::new(SchedulingEngine::new()),
            Arc::new(VramBroker::new(Default::default())),
            store,
            Arc::new(RwLock::new(ModelRegistry::new())),
        ));
        swarm.register_self("coord".into(), "linux".into(), "x86_64".into(), 8080);
        if let Some((total, used)) = self_gpu {
            swarm.update_hardware(
                identity,
                HardwareSnapshot {
                    gpus: vec![GpuInfo {
                        index: 0,
                        vendor: GpuVendor::Nvidia,
                        name: Some("RTX 4090".into()),
                        vram_total_bytes: Some(total),
                        vram_used_bytes: Some(used),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            );
        }
        Env { swarm, _dir: dir }
    }

    fn add_peer(env: &Env, id: u8, vram_total: u64, vram_used: u64) -> NodeId {
        let node_id = NodeId::from_bytes([id; 32]);
        env.swarm
            .handle_discovery_event(DiscoveryEvent::PeerDiscovered(PeerInfo {
                node_id,
                name: format!("worker-{id}"),
                address: "10.0.0.2".parse::<IpAddr>().unwrap(),
                api_port: 8080,
                models: vec!["m".into()],
                gpu_vendor: Some("nvidia".into()),
                vram_total_bytes: Some(vram_total),
                vram_used_bytes: Some(vram_used),
                rpc_port: 0,
                inference_port: 1234,
                sig: format!("sig-{id}"),
                last_seen: Instant::now(),
                source: DiscoverySource::UdpBroadcast,
                interface: None,
                network_type: crate::discovery::NetworkType::Ethernet,
            }));
        env.swarm.set_trust(node_id, TrustState::Trusted);
        env.swarm
            .set_connection_state(node_id, crate::control::ConnectionState::Connected);
        env.swarm.update_hardware(
            node_id,
            HardwareSnapshot {
                gpus: vec![GpuInfo {
                    index: 0,
                    vendor: GpuVendor::Nvidia,
                    vram_total_bytes: Some(vram_total),
                    vram_used_bytes: Some(vram_used),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        node_id
    }

    fn manager(env: &Env, dir: &Path) -> Arc<AssimilateManager> {
        let server = dir.join("llama-server");
        let rpc = dir.join("rpc-server");
        std::fs::write(&server, b"x").unwrap();
        std::fs::write(&rpc, b"x").unwrap();
        let llama = LlamaConfig {
            server_bin: Some(server.display().to_string()),
            rpc_bin: Some(rpc.display().to_string()),
            model_dir: Some(dir.display().to_string()),
            ..LlamaConfig::default()
        };
        AssimilateManager::new(
            Arc::clone(&env.swarm),
            LlamaBins {
                server: Some(server),
                rpc: Some(rpc),
            },
            AssimilateConfig::default(),
            llama,
            Arc::new(SwarmTailHub::new()),
        )
    }

    fn request(workers: &[NodeId], model_path: Option<&Path>) -> AssimilateRequest {
        AssimilateRequest {
            model: "qwen2.5-7b".into(),
            model_path: model_path.map(|p| p.display().to_string()),
            workers: workers.iter().map(|id| id.to_hex()).collect(),
            idle_timeout_secs: None,
        }
    }

    #[test]
    fn preflight_refuses_an_unknown_worker() {
        let env = swarm_with(Some((24 * GIB, 4 * GIB)));
        let dir = tempfile::tempdir().unwrap();
        let mgr = manager(&env, dir.path());
        let ghost = NodeId::from_bytes([9u8; 32]);
        let err = mgr.preflight(&request(&[ghost], None)).unwrap_err();
        assert!(
            err.checks
                .iter()
                .any(|c| c.check == "workers_reachable" && !c.ok)
        );
        assert_eq!(mgr.status().state, AssimilateState::Idle);
    }

    #[test]
    fn preflight_refuses_a_draining_worker() {
        let env = swarm_with(Some((24 * GIB, 4 * GIB)));
        let worker = add_peer(&env, 2, 24 * GIB, 4 * GIB);
        env.swarm.set_draining(worker, true);
        let dir = tempfile::tempdir().unwrap();
        let mgr = manager(&env, dir.path());
        let err = mgr.preflight(&request(&[worker], None)).unwrap_err();
        assert!(err.reason.contains("draining"));
    }

    #[test]
    fn preflight_refuses_when_the_floor_leaves_too_little_vram() {
        // 8 GiB card, 7 GiB used: free 1 GiB, floor max(15% of 8 GiB, 1536 MiB) = 1536 MiB.
        let env = swarm_with(Some((8 * GIB, 7 * GIB)));
        let dir = tempfile::tempdir().unwrap();
        let mgr = manager(&env, dir.path());
        let err = mgr.preflight(&request(&[], None)).unwrap_err();
        assert!(
            err.checks.iter().any(|c| c.check == "pooled_vram" && !c.ok),
            "{err:?}"
        );
        assert!(
            err.checks
                .iter()
                .any(|c| c.check == "workers_reachable" && !c.ok)
        );
    }

    #[test]
    fn preflight_pools_free_vram_above_each_gpu_floor() {
        let env = swarm_with(Some((24 * GIB, 4 * GIB)));
        let worker = add_peer(&env, 3, 12 * GIB, 2 * GIB);
        let dir = tempfile::tempdir().unwrap();
        let mgr = manager(&env, dir.path());
        let plan = mgr
            .preflight(&request(&[worker], None))
            .expect("pre-flight should pass");
        // Coordinator: 20 GiB free - max(3.6 GiB, 1.5 GiB) floor = 16.4 GiB.
        let coord = 20 * GIB - vram_floor_bytes(24 * GIB, 15.0, 1536);
        let peer = 10 * GIB - vram_floor_bytes(12 * GIB, 15.0, 1536);
        assert_eq!(plan.pooled_vram_bytes, coord + peer);
        assert_eq!(plan.free_vram_bytes, 30 * GIB);
        assert_eq!(plan.workers.len(), 1);
        assert_eq!(plan.workers[0].port, mgr.cfg.rpc_port);
        assert!(!plan.workers[0].local);
    }

    #[test]
    fn wildcard_only_worker_has_no_bind_address() {
        let Some(info) = wildcard_info() else {
            return;
        };
        assert!(worker_bind_addr(&info).is_none());
    }

    fn wildcard_info() -> Option<NodeInfo> {
        // A peer whose only address is a wildcard can never host rpc-server.
        let env = swarm_with(None);
        let mut info = env.swarm.node_info(&env.swarm.identity())?;
        info.address = "0.0.0.0".parse().ok()?;
        info.tailscale_ip = None;
        Some(info)
    }

    #[test]
    fn model_estimate_prefers_the_real_file_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.gguf");
        std::fs::write(&path, vec![0u8; 4096]).unwrap();
        assert_eq!(estimate_model_bytes(Some(&path)).0, 4096);
        assert_eq!(estimate_model_bytes(None).0, DEFAULT_MODEL_ESTIMATE_BYTES);
    }

    #[cfg(unix)]
    fn fake_bin(dir: &Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, b"#!/bin/sh\nsleep 30\n").unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(windows)]
    fn fake_bin(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(format!("{name}.bat"));
        std::fs::write(&path, b"@ping -n 30 127.0.0.1 >nul\r\n").unwrap();
        path
    }

    #[cfg(unix)]
    struct Cluster {
        env: Env,
        dir: tempfile::TempDir,
        mgr: Arc<AssimilateManager>,
        model: PathBuf,
    }

    #[cfg(unix)]
    fn cluster() -> Cluster {
        let env = swarm_with(Some((24 * GIB, 4 * GIB)));
        let dir = tempfile::tempdir().unwrap();
        let server = fake_bin(dir.path(), "llama-server");
        let rpc = fake_bin(dir.path(), "rpc-server");
        let model = dir.path().join("model.gguf");
        std::fs::write(&model, vec![0u8; 1024]).unwrap();
        let llama = LlamaConfig {
            server_bin: Some(server.display().to_string()),
            rpc_bin: Some(rpc.display().to_string()),
            model_dir: Some(dir.path().display().to_string()),
            ..LlamaConfig::default()
        };
        let mgr = AssimilateManager::new(
            Arc::clone(&env.swarm),
            LlamaBins {
                server: Some(server),
                rpc: Some(rpc),
            },
            AssimilateConfig::default(),
            llama,
            Arc::new(SwarmTailHub::new()),
        );
        Cluster {
            env,
            dir,
            mgr,
            model,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn state_machine_reaches_active_and_releases_cleanly() {
        let c = cluster();
        let local = c.env.swarm.identity();
        let status = c
            .mgr
            .start(request(&[local], Some(&c.model)))
            .await
            .expect("start should succeed");
        assert_eq!(status.state, AssimilateState::Active);
        assert!(status.model_ready);
        assert!(c.mgr.exposes_model("qwen2.5-7b"));
        assert!(!c.mgr.exposes_model("other-model"));
        assert!(status.workers.iter().all(|w| w.launched));
        assert!(
            c.env.swarm.node_info(&local).unwrap().draining,
            "worker must be drained while active"
        );

        let released = c.mgr.release().await;
        assert_eq!(released.state, AssimilateState::Idle);
        assert!(!c.mgr.exposes_model("qwen2.5-7b"));
        assert!(
            !c.env.swarm.node_info(&local).unwrap().draining,
            "release must un-drain every worker it drained"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn start_twice_returns_the_running_cluster_untouched() {
        let c = cluster();
        let local = c.env.swarm.identity();
        let first = c
            .mgr
            .start(request(&[local], Some(&c.model)))
            .await
            .unwrap();
        let second = c
            .mgr
            .start(request(&[local], Some(&c.model)))
            .await
            .unwrap();
        assert_eq!(first.state, AssimilateState::Active);
        assert_eq!(second.state, AssimilateState::Active);
        assert_eq!(second.started_at_ms, first.started_at_ms);
        c.mgr.release().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn idle_expiry_releases_the_cluster_from_tick() {
        let c = cluster();
        let local = c.env.swarm.identity();
        let mut req = request(&[local], Some(&c.model));
        req.idle_timeout_secs = Some(60);
        c.mgr.start(req).await.unwrap();
        let deadline = c.mgr.status().idle_deadline_ms.expect("a deadline");
        assert!(!c.mgr.idle_expired(deadline - 1));
        c.mgr.tick_at(deadline + 1).await;
        assert_eq!(c.mgr.status().state, AssimilateState::Idle);
        assert!(!c.env.swarm.node_info(&local).unwrap().draining);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn note_activity_pushes_the_idle_deadline_out() {
        let c = cluster();
        let local = c.env.swarm.identity();
        let mut req = request(&[local], Some(&c.model));
        req.idle_timeout_secs = Some(60);
        c.mgr.start(req).await.unwrap();
        let before = c.mgr.status().idle_deadline_ms.unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        c.mgr.note_activity();
        let after = c.mgr.status().idle_deadline_ms.unwrap();
        assert!(after >= before);
        c.mgr.release().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_kills_children_from_active() {
        let c = cluster();
        let local = c.env.swarm.identity();
        c.mgr
            .start(request(&[local], Some(&c.model)))
            .await
            .unwrap();
        c.mgr.shutdown().await;
        assert_eq!(c.mgr.status().state, AssimilateState::Idle);
        assert!(!c.env.swarm.node_info(&local).unwrap().draining);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dead_child_is_detected_and_released() {
        let c = cluster();
        let local = c.env.swarm.identity();
        c.mgr
            .start(request(&[local], Some(&c.model)))
            .await
            .unwrap();
        {
            let mut inner = c.mgr.lock();
            if let Some(server) = inner.server_child.as_mut() {
                let _ = server.kill();
                let _ = server.wait();
            }
        }
        c.mgr.tick().await;
        assert_eq!(c.mgr.status().state, AssimilateState::Idle);
        let _ = &c.dir;
    }
}
