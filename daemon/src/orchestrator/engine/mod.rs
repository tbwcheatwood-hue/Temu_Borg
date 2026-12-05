//! Workflow execution. One in-memory state, optional SQLite checkpoints, existing models for inference.

mod exec;
pub mod state;

#[cfg(test)]
mod tests;

pub use state::{
    devices_from_hardware, CompleteRequest, CompleteResponse, Completer, Event, ToolEvidence,
    Workflow, WorkflowNode,
};

use crate::config::OrchestratorConfig;
use crate::orchestrator::breaker::{BreakerConfig, BreakerState, Breakers};
use crate::orchestrator::gpu::{GpuDevice, GpuPolicy, GpuScheduler};
use crate::orchestrator::plan;
use crate::orchestrator::select::ModelCand;
use crate::orchestrator::types::{AgentRole, NodeSpec, NodeState, TaskRequest};
use crate::store::Store;
use state::{repair_judge_specs, Inner};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

pub struct Orchestrator {
    cfg: OrchestratorConfig,
    inner: Mutex<Inner>,
    events: broadcast::Sender<Event>,
}

impl Orchestrator {
    pub fn new(cfg: OrchestratorConfig, store: Option<Arc<Store>>) -> Arc<Self> {
        let (events, _) = broadcast::channel(64);
        let breakers = Breakers::new(BreakerConfig {
            max_tokens: cfg.max_tokens_per_agent,
            max_turns: cfg.max_turns_per_agent,
            repetition_ngram: cfg.repetition_ngram,
            repetition_threshold: cfg.repetition_threshold,
            max_wall: Duration::from_secs(cfg.agent_timeout_secs),
            cooldown: Duration::from_secs(cfg.breaker_cooldown_secs),
            max_retries: cfg.max_retries,
            max_depth: cfg.max_delegation_depth,
        });
        let gpus = GpuScheduler::new(GpuPolicy {
            safety_margin: cfg.vram_safety_margin_bytes,
            temp_limit: cfg.temp_limit_celsius,
            temp_resume: cfg.temp_resume_celsius,
            power_limit: (cfg.power_limit_watts > 0.0).then_some(cfg.power_limit_watts),
            kv_bytes_per_token: cfg.kv_bytes_per_token,
            multi_gpu_backend: cfg.multi_gpu_backend,
        });
        Arc::new(Self {
            cfg,
            inner: Mutex::new(Inner { workflows: HashMap::new(), cancel: HashMap::new(), breakers, gpus, store }),
            events,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub fn enabled(&self) -> bool {
        self.cfg.enabled
    }

    pub fn wants_diff_review(&self) -> bool {
        self.cfg.enabled && self.cfg.mode == crate::config::OrchestratorMode::Consensus
    }

    pub fn observe_host(&self, total: Option<u64>, available: Option<u64>, reserve: u64, offload: bool) {
        let mut inner = self.inner.lock().expect("orchestrator");
        inner.gpus.observe_host(total, available, reserve, offload);
        let pressure = inner.gpus.ram_pressure();
        if pressure {
            inner.breakers.trip("memory:ram", "available system RAM is inside the reserve");
        } else if inner.breakers.state_of("memory:ram") != BreakerState::Closed {
            inner.breakers.succeed("memory:ram");
        }
    }

    pub fn observe_gpus(&self, devices: Vec<GpuDevice>) {
        let mut inner = self.inner.lock().expect("orchestrator");
        inner.gpus.observe(devices);
        let heat = inner.gpus.slot_heat();
        let multi = heat.iter().map(|(node, _, _)| node.as_str()).collect::<std::collections::HashSet<_>>().len() > 1;
        for (node, index, hot) in heat {
            let key = if multi { format!("gpu:{node}:{index}") } else { format!("gpu:{index}") };
            if hot {
                inner.breakers.trip(&key, "gpu is above the thermal or power limit");
            } else if inner.breakers.state_of(&key) != BreakerState::Closed {
                inner.breakers.succeed(&key);
            }
        }
    }

    /// Update the per-node network circuit breaker.
    /// `unavailable` is true only after three missed heartbeats. One clean
    /// check closes the breaker, including a half-open trial.
    pub fn observe_peer_network(&self, node_id: &str, unavailable: bool, reason: &str) {
        let mut inner = self.inner.lock().expect("orchestrator");
        let key = format!("node:{node_id}");
        if unavailable {
            let msg = if reason.is_empty() {
                "peer network unavailable"
            } else {
                reason
            };
            inner.breakers.trip(&key, msg);
        } else if inner.breakers.state_of(&key) != BreakerState::Closed {
            inner.breakers.succeed(&key);
        }
    }

    pub fn cancel(&self, id: &str) -> bool {
        let inner = self.inner.lock().expect("orchestrator");
        let Some(flag) = inner.cancel.get(id) else {
            return false;
        };
        flag.store(true, Ordering::SeqCst);
        true
    }

    pub fn workflow(&self, id: &str) -> Option<Workflow> {
        let inner = self.inner.lock().expect("orchestrator");
        inner.workflows.get(id).cloned().or_else(|| Self::load_store(inner.store.as_ref(), id))
    }

    pub fn workflows(&self) -> Vec<Workflow> {
        let inner = self.inner.lock().expect("orchestrator");
        let mut by_id = HashMap::new();
        if let Some(store) = &inner.store
            && let Ok(rows) = store.list_workflows(50)
        {
            for (_status, body) in rows {
                if let Ok(workflow) = serde_json::from_str::<Workflow>(&body) {
                    by_id.insert(workflow.id.clone(), workflow);
                }
            }
        }
        for (id, workflow) in &inner.workflows {
            by_id.insert(id.clone(), workflow.clone());
        }
        let mut list: Vec<Workflow> = by_id.into_values().collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    pub fn cached_workflow_count(&self) -> usize {
        self.inner.lock().expect("orchestrator").workflows.len()
    }

    pub fn status_json(&self) -> serde_json::Value {
        let inner = self.inner.lock().expect("orchestrator");
        let active = inner.workflows.values().filter(|workflow| workflow.status == NodeState::Running).count();
        let current = inner.workflows.values().find(|workflow| workflow.status == NodeState::Running);
        let breakers: Vec<serde_json::Value> = inner
            .breakers
            .states()
            .into_iter()
            .filter(|(_, state, _)| *state != BreakerState::Closed)
            .map(|(key, state, reason)| serde_json::json!({ "key": key, "state": format!("{state:?}").to_lowercase(), "reason": reason }))
            .collect();
        let gpus: Vec<serde_json::Value> = inner
            .gpus
            .devices()
            .into_iter()
            .map(|gpu| {
                serde_json::json!({
                    "index": gpu.index,
                    "name": gpu.name,
                    "uuid": gpu.uuid,
                    "vram_total": gpu.vram_total,
                    "vram_used": gpu.vram_used,
                    "utilization": gpu.utilization,
                    "temperature_c": gpu.temperature_c,
                    "power_watts": gpu.power_watts,
                    "node_id": gpu.node_id,
                    "hot": inner.gpus.hot().contains(&gpu.index),
                })
            })
            .collect();
        let (ram_total, ram_available, ram_reserve, offload, ram_reserved) = inner.gpus.host_snapshot();
        let pressure = inner.gpus.ram_pressure();
        serde_json::json!({
            "enabled": self.cfg.enabled,
            "mode": self.cfg.mode.to_string(),
            "active_workflows": active,
            "current_task": current.map(|workflow| &workflow.prompt),
            "current_id": current.map(|workflow| &workflow.id),
            "agents": current.map(|workflow| workflow.nodes.iter().filter(|node| node.state == NodeState::Running).map(|node| node.role.as_str()).collect::<Vec<_>>()).unwrap_or_default(),
            "consensus": current.and_then(|workflow| workflow.consensus.as_ref()).map(|consensus| &consensus.verdict),
            "gpus": gpus,
            "circuit_breakers": breakers,
            "multi_gpu_backend": self.cfg.multi_gpu_backend,
            "memory": {
                "ram_total": ram_total,
                "ram_available": ram_available,
                "ram_reserve": ram_reserve,
                "ram_reserved": ram_reserved,
                "pressure": pressure,
                "source": if ram_total.is_some() { "sysinfo" } else { "unmeasured" },
                "lm_studio_gpu_offload": offload,
                "note": "lm_studio_gpu_offload is the installed lms load --gpu ratio (off, max, or 0..1). It is not a second VRAM pool and it does not add the two GPUs together. Layer placement is reported only as the ratio passed to LM Studio.",
            },
        })
    }

    pub async fn run(&self, task: TaskRequest, catalog: &[ModelCand], completer: &dyn Completer) -> Result<Workflow, String> {
        if !self.cfg.enabled {
            return Err("orchestrator is disabled".into());
        }
        let class = plan::classify(&task.prompt);
        let mode = task.mode;
        let id = task.id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        if let Some(existing) = self.workflow(&id)
            && existing.status == NodeState::Completed
            && !existing.final_text.is_empty()
        {
            return Ok(existing);
        }
        let specs = if plan::prefers_direct(mode, &class) {
            vec![NodeSpec { id: "synthesizer".into(), role: AgentRole::Synthesizer, depends_on: vec![], depth: 1, judge: None }]
        } else {
            plan::blueprint(mode, &class, self.cfg.max_delegation_depth)
        };
        let nodes = specs
            .iter()
            .map(|spec| WorkflowNode {
                id: spec.id.clone(),
                role: spec.role,
                depends_on: spec.depends_on.clone(),
                depth: spec.depth,
                state: NodeState::Pending,
                model: None,
                substituted_from: None,
                gpu_index: None,
                placement: String::new(),
                output: String::new(),
                error: None,
                verdict: None,
                tools: Vec::new(),
            })
            .collect();
        let workflow = Workflow {
            id: id.clone(),
            prompt: task.prompt.clone(),
            mode,
            class,
            status: NodeState::Running,
            nodes,
            consensus: None,
            final_text: String::new(),
            error: None,
            trace: vec!["task planned".into()],
            rounds: 0,
            repeats: HashMap::new(),
            tools_enabled: task.tools,
        };
        {
            let mut inner = self.inner.lock().expect("orchestrator");
            if inner.workflows.get(&id).map(|item| item.status) == Some(NodeState::Running) {
                return Err("workflow is already running".into());
            }
            inner.cancel.insert(id.clone(), Arc::new(AtomicBool::new(false)));
            inner.workflows.insert(id.clone(), workflow);
        }
        self.publish(&id, "TaskPlanned", mode.to_string());
        self.execute(&id, &specs, catalog, completer, task.preferred_model.as_deref(), task.max_tokens).await;
        self.workflow(&id).ok_or_else(|| "workflow disappeared".into())
    }

    /// Continue a checkpointed workflow. Completed nodes are not run again.
    pub async fn resume(&self, id: &str, catalog: &[ModelCand], completer: &dyn Completer) -> Result<Workflow, String> {
        let workflow = self.workflow(id).ok_or_else(|| "workflow not found".to_string())?;
        if workflow.status == NodeState::Running {
            return Err("workflow is already running".into());
        }
        let specs: Vec<NodeSpec> = workflow
            .nodes
            .iter()
            .map(|node| NodeSpec {
                id: node.id.clone(),
                role: node.role,
                depends_on: node.depends_on.clone(),
                depth: node.depth,
                judge: node.verdict.as_ref().map(|verdict| verdict.kind),
            })
            .collect();
        // Judge nodes that have not finished still carry their kind on the spec via the verdict only after a run.
        // Rebuild the kind from the id when the verdict is empty.
        let specs = repair_judge_specs(specs);
        {
            let mut inner = self.inner.lock().expect("orchestrator");
            let stored = inner.workflows.entry(id.to_string()).or_insert(workflow);
            stored.status = NodeState::Running;
            stored.error = None;
            inner.cancel.entry(id.to_string()).or_insert_with(|| Arc::new(AtomicBool::new(false))).store(false, Ordering::SeqCst);
        }
        self.publish(id, "WorkflowResumed", "continuing from the last checkpoint");
        self.execute(id, &specs, catalog, completer, None, 512).await;
        self.workflow(id).ok_or_else(|| "workflow disappeared".into())
    }

}
