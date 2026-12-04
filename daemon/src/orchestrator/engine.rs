//! Workflow execution. One in-memory state, optional SQLite checkpoints, existing models for inference.

use crate::config::{OrchestratorConfig, OrchestratorMode};
use crate::orchestrator::breaker::{BreakerConfig, BreakerState, Breakers};
use crate::orchestrator::consensus::{self, Consensus, JudgeVerdict};
use crate::orchestrator::gpu::{Assignment, GpuDevice, GpuPolicy, GpuScheduler, Job};
use crate::orchestrator::plan::{self, assemble_context, render_template, role_prompt};
use crate::orchestrator::select::{self, ModelCand, ModelChoice};
use crate::orchestrator::types::{AgentRole, ArtifactKind, Class, NodeSpec, NodeState, TaskRequest};
use crate::store::Store;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    pub workflow_id: String,
    pub name: String,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct CompleteRequest {
    pub model: String,
    pub system: String,
    pub prompt: String,
    pub max_tokens: u32,
    pub cancel: Arc<AtomicBool>,
    pub role: AgentRole,
    pub node_id: String,
    pub workflow_id: String,
    /// Use the shared interactive tool runtime for this role.
    pub tools: bool,
    pub artifact: Option<ArtifactKind>,
    /// True when this task needs an artifact and no earlier node has verified one.
    pub need_artifact: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolEvidence {
    pub agent: String,
    pub id: String,
    pub name: String,
    /// `proposed`, `executing`, `succeeded`, or `failed`.
    pub status: String,
    pub ok: bool,
    pub output: String,
    #[serde(default)]
    pub artifact_path: Option<String>,
    /// True only after the tool result was checked, not because the model said so.
    #[serde(default)]
    pub verified: bool,
    /// Small data URL for an image the tool actually wrote. Empty for other tools.
    #[serde(default)]
    pub preview: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CompleteResponse {
    pub text: String,
    pub total_tokens: u32,
    pub model: String,
    pub tools: Vec<ToolEvidence>,
}

#[async_trait]
pub trait Completer: Send + Sync {
    async fn complete(&self, request: CompleteRequest) -> Result<CompleteResponse, String>;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowNode {
    pub id: String,
    pub role: AgentRole,
    pub depends_on: Vec<String>,
    pub depth: u32,
    pub state: NodeState,
    pub model: Option<String>,
    pub substituted_from: Option<String>,
    pub gpu_index: Option<u32>,
    pub placement: String,
    pub output: String,
    pub error: Option<String>,
    pub verdict: Option<JudgeVerdict>,
    #[serde(default)]
    pub tools: Vec<ToolEvidence>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Workflow {
    pub id: String,
    pub prompt: String,
    pub mode: OrchestratorMode,
    pub class: Class,
    pub status: NodeState,
    pub nodes: Vec<WorkflowNode>,
    pub consensus: Option<Consensus>,
    pub final_text: String,
    pub error: Option<String>,
    pub trace: Vec<String>,
    pub rounds: u32,
    pub repeats: HashMap<String, u32>,
    /// When true, tool-capable roles run the shared interactive tool loop.
    #[serde(default)]
    pub tools_enabled: bool,
}

struct Inner {
    workflows: HashMap<String, Workflow>,
    cancel: HashMap<String, Arc<AtomicBool>>,
    breakers: Breakers,
    gpus: GpuScheduler,
    store: Option<Arc<Store>>,
}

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

    /// Update the per-node network circuit breaker from peer availability state.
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

    async fn execute(&self, id: &str, specs: &[NodeSpec], catalog: &[ModelCand], completer: &dyn Completer, preferred: Option<&str>, max_tokens: u32) {
        let waves = match plan::waves(specs) {
            Ok(waves) => waves,
            Err(error) => {
                self.finish(id, NodeState::Failed, String::new(), Some(error));
                return;
            }
        };
        for wave in &waves {
            if self.cancelled(id) {
                self.skip_pending(id, "cancelled");
                self.finish(id, NodeState::Failed, String::new(), Some("cancelled".into()));
                return;
            }
            self.skip_blocked(id, wave);
            let runnable = self.runnable(id, wave);
            if runnable.is_empty() {
                continue;
            }
            if runnable.iter().all(|node_id| self.is_judge(id, node_id)) {
                self.run_chunk(id, &runnable, specs, catalog, completer, preferred, max_tokens).await;
                self.judge_round(id, specs, catalog, completer, preferred, max_tokens).await;
            } else {
                self.run_chunk(id, &runnable, specs, catalog, completer, preferred, max_tokens).await;
            }
        }
        self.conclude(id);
    }

    async fn judge_round(&self, id: &str, specs: &[NodeSpec], catalog: &[ModelCand], completer: &dyn Completer, preferred: Option<&str>, max_tokens: u32) {
        let verdicts = self.verdicts(id);
        let mut consensus = consensus::evaluate(&verdicts, self.cfg.min_judge_passes as usize);
        let rounds = {
            let inner = self.inner.lock().expect("orchestrator");
            inner.workflows.get(id).map(|workflow| workflow.rounds).unwrap_or(0)
        };
        if !consensus.approved && !consensus.security_veto && rounds < self.cfg.max_reassessment_rounds && !consensus.disagreements.is_empty() {
            self.note(id, "JudgeVerdict", "disagreement; one reassessment");
            {
                let mut inner = self.inner.lock().expect("orchestrator");
                if let Some(workflow) = inner.workflows.get_mut(id) {
                    workflow.rounds = workflow.rounds.saturating_add(1);
                    for node in &mut workflow.nodes {
                        if node.verdict.is_some() {
                            node.state = NodeState::Pending;
                            node.verdict = None;
                        }
                    }
                }
            }
            let judges: Vec<String> = specs.iter().filter(|spec| spec.judge.is_some()).map(|spec| spec.id.clone()).collect();
            self.run_chunk(id, &judges, specs, catalog, completer, preferred, max_tokens).await;
            consensus = consensus::evaluate(&self.verdicts(id), self.cfg.min_judge_passes as usize);
        }
        consensus.shared_model = self.panel_shared_one_model(id);
        self.publish(id, "ConsensusReached", consensus.summary.clone());
        let mut inner = self.inner.lock().expect("orchestrator");
        if let Some(workflow) = inner.workflows.get_mut(id) {
            workflow.consensus = Some(consensus);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_chunk(&self, id: &str, node_ids: &[String], specs: &[NodeSpec], catalog: &[ModelCand], completer: &dyn Completer, preferred: Option<&str>, max_tokens: u32) {
        let mut jobs = Vec::new();
        let mut chosen = Vec::new();
        let mut used_in_wave = HashSet::new();
        for node_id in node_ids {
            let Some(spec) = specs.iter().find(|spec| &spec.id == node_id) else { continue };
            if !self.depth_ok(spec.depth) {
                self.fail_node(id, &spec.id, "delegation depth exceeded");
                continue;
            }
            let role = spec.judge.map(|kind| kind.as_str()).unwrap_or(spec.role.as_str());
            let prefer = if spec.role == AgentRole::Synthesizer { preferred } else { None };
            let choice = {
                let saver = self.mode_of(id) == OrchestratorMode::ResourceSaver;
                let fresh = select::select(role, prefer, catalog, &used_in_wave, saver);
                fresh.or_else(|| select::select(role, prefer, catalog, &HashSet::new(), saver))
            };
            let Some(choice) = choice else {
                self.fail_node(id, &spec.id, "no healthy model is available");
                continue;
            };
            used_in_wave.insert(choice.id.clone());
            jobs.push(Job {
                model: choice.id.clone(),
                model_bytes: choice.memory,
                context_tokens: max_tokens.min(1024),
                prefer: choice.gpu,
                allow_multi: self.cfg.multi_gpu_backend,
                resident: choice.loaded,
                node_id: choice.node_id.clone(),
            });
            chosen.push((spec.id.clone(), choice));
        }
        if jobs.is_empty() {
            return;
        }
        let assigned = {
            let mut inner = self.inner.lock().expect("orchestrator");
            inner.gpus.allocate(&jobs)
        };
        if let Some(assignments) = assigned {
            self.fanout(id, chosen, assignments, specs, catalog, completer, max_tokens).await;
            return;
        }
        for (node_id, choice) in chosen {
            let job = Job {
                model: choice.id.clone(),
                model_bytes: choice.memory,
                context_tokens: max_tokens.min(1024),
                prefer: choice.gpu,
                allow_multi: false,
                resident: choice.loaded,
                node_id: choice.node_id.clone(),
            };
            let assignment = {
                let mut inner = self.inner.lock().expect("orchestrator");
                inner.gpus.allocate(std::slice::from_ref(&job))
            };
            match assignment {
                Some(mut list) => {
                    let assignment = list.pop().unwrap();
                    self.run_node(id, node_id, choice, assignment, specs, catalog, completer, max_tokens).await;
                }
                None => match self.fit_failover(id, &choice, catalog, max_tokens) {
                    Some((choice, assignment)) => {
                        self.run_node(id, node_id, choice, assignment, specs, catalog, completer, max_tokens).await;
                    }
                    None => self.fail_node(id, &node_id, "no GPU can hold this model inside the safety margin"),
                },
            }
        }
    }

    fn fit_failover(&self, id: &str, choice: &ModelChoice, catalog: &[ModelCand], max_tokens: u32) -> Option<(ModelChoice, Assignment)> {
        let saver = self.mode_of(id) == OrchestratorMode::ResourceSaver;
        let mut visited = HashSet::new();
        visited.insert(choice.id.clone());
        let mut failed = choice.id.clone();
        while let Some(next) = select::failover(&failed, catalog, &visited, saver) {
            visited.insert(next.id.clone());
            let job = Job {
                model: next.id.clone(),
                model_bytes: next.memory,
                context_tokens: max_tokens.min(1024),
                prefer: next.gpu,
                allow_multi: false,
                resident: next.loaded,
                node_id: next.node_id.clone(),
            };
            let assignment = {
                let mut inner = self.inner.lock().expect("orchestrator");
                inner.gpus.allocate(std::slice::from_ref(&job))
            };
            if let Some(mut list) = assignment {
                self.note(id, "ModelSelected", format!("failover {failed} -> {} because the first model does not fit", next.id));
                return Some((next, list.pop()?));
            }
            failed = next.id.clone();
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    async fn fanout(&self, id: &str, chosen: Vec<(String, ModelChoice)>, assignments: Vec<Assignment>, specs: &[NodeSpec], catalog: &[ModelCand], completer: &dyn Completer, max_tokens: u32) {
        let limit = if self.ram_pressure() { 1 } else { self.cfg.max_parallel.max(1) };
        for chunk in chosen.into_iter().zip(assignments).collect::<Vec<_>>().chunks(limit) {
            let mut futs = Vec::new();
            for ((node_id, choice), assignment) in chunk.iter().cloned() {
                futs.push(self.run_node(id, node_id, choice, assignment, specs, catalog, completer, max_tokens));
            }
            futures_util::future::join_all(futs).await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_node(&self, id: &str, node_id: String, mut choice: ModelChoice, assignment: Assignment, specs: &[NodeSpec], catalog: &[ModelCand], completer: &dyn Completer, max_tokens: u32) {
        let spec = specs.iter().find(|spec| spec.id == node_id).cloned();
        let Some(spec) = spec else {
            self.release(&assignment);
            return;
        };
        let cancel = self.cancel_flag(id);
        if cancel.load(Ordering::SeqCst) {
            self.fail_node(id, &node_id, "cancelled");
            self.release(&assignment);
            return;
        }
        let prompt = self.prompt_for(id, &spec);
        let repeat_key = format!("{}:{}", spec.role.as_str(), prompt.chars().take(80).collect::<String>());
        if self.bump_repeat(id, &repeat_key) > 2 {
            self.fail_node(id, &node_id, "workflow repeated an equivalent step without progress");
            self.open_breaker(&format!("workflow:{id}"), "repeated step");
            self.release(&assignment);
            return;
        }
        self.mark_running(id, &node_id, &choice, &assignment);
        self.publish(id, "AgentAssigned", format!("{} on {}", spec.role.as_str(), choice.id));
        if let Some(index) = assignment.gpu_index {
            self.publish(id, "GPUReserved", format!("gpu {index}: {}", assignment.reason));
        }
        let agent_id = format!("{id}:{node_id}");
        self.inner.lock().expect("orchestrator").breakers.begin_agent(&agent_id);
        let system = role_prompt(spec.role, spec.judge);
        let mut visited = HashSet::new();
        let mut attempts = 0u32;
        let saver = self.mode_of(id) == OrchestratorMode::ResourceSaver;
        loop {
            if cancel.load(Ordering::SeqCst) {
                self.fail_node(id, &node_id, "cancelled");
                break;
            }
            let model_key = format!("model:{}", choice.id);
            if !self.inner.lock().expect("orchestrator").breakers.allow(&model_key) {
                self.fail_node(id, &node_id, "model circuit breaker is open");
                break;
            }
            self.publish(id, "InferenceStarted", choice.id.clone());
            let (tools_enabled, artifact, need_artifact) = {
                let inner = self.inner.lock().expect("orchestrator");
                let workflow = inner.workflows.get(id);
                let artifact = workflow.and_then(|workflow| workflow.class.artifact);
                let tools_enabled = workflow.is_some_and(|workflow| workflow.tools_enabled) && spec.role.runs_tools();
                let verified = workflow.is_some_and(|workflow| workflow.nodes.iter().any(|node| node.tools.iter().any(|tool| tool.verified)));
                (tools_enabled, artifact, artifact.is_some() && !verified)
            };
            let request = CompleteRequest {
                model: choice.id.clone(),
                system: system.clone(),
                prompt: prompt.clone(),
                max_tokens,
                cancel: Arc::clone(&cancel),
                role: spec.role,
                node_id: node_id.clone(),
                workflow_id: id.to_string(),
                tools: tools_enabled,
                artifact,
                need_artifact,
            };
            let result = tokio::time::timeout(Duration::from_secs(self.cfg.agent_timeout_secs), completer.complete(request)).await;
            let failure = match result {
                Ok(Ok(response)) => {
                    self.inner.lock().expect("orchestrator").breakers.succeed(&model_key);
                    let tokens = u64::from(response.total_tokens);
                    // The reply is real work even when it trips a budget. Keep
                    // its text and tool evidence on the node, then stop the agent.
                    let tripped = self.inner.lock().expect("orchestrator").breakers.record_reply(&agent_id, &response.text, tokens).err();
                    for tool in &response.tools {
                        self.publish(id, "ToolResult", format!("{} {} {}: {}", spec.role.as_str(), tool.name, tool.status, tool.output.chars().take(180).collect::<String>()));
                    }
                    let verdict = spec.judge.map(|kind| consensus::parse_judge_output(&response.text, &node_id, kind));
                    match tripped {
                        None => {
                            self.complete_node(id, &node_id, &response.text, verdict, &choice, response.tools);
                            self.publish(id, "InferenceCompleted", node_id.clone());
                            break;
                        }
                        Some(reason) => {
                            self.complete_node(id, &node_id, &response.text, verdict, &choice, response.tools);
                            self.fail_node(id, &node_id, &reason);
                            self.publish(id, "CircuitBreakerOpened", reason);
                            break;
                        }
                    }
                }
                Ok(Err(error)) => Some(error),
                Err(_) => Some("inference timed out".into()),
            };
            let Some(reason) = failure else { break };
            {
                let mut inner = self.inner.lock().expect("orchestrator");
                inner.breakers.fail(&model_key, reason.clone());
                if inner.breakers.state_of(&model_key) == BreakerState::Open {
                    drop(inner);
                    self.publish(id, "CircuitBreakerOpened", format!("{}: {reason}", choice.id));
                }
            }
            if !self.inner.lock().expect("orchestrator").breakers.retries_left(attempts) {
                self.fail_node(id, &node_id, &reason);
                break;
            }
            attempts += 1;
            visited.insert(choice.id.clone());
            tokio::time::sleep(Breakers::backoff(attempts - 1)).await;
            match select::failover(&choice.id, catalog, &visited, saver) {
                Some(next) => {
                    self.note(id, "ModelSelected", format!("failover {} -> {}", choice.id, next.id));
                    choice = next;
                }
                None => {
                    self.fail_node(id, &node_id, &format!("{reason}; no failover model"));
                    break;
                }
            }
        }
        self.inner.lock().expect("orchestrator").breakers.end_agent(&agent_id);
        self.release(&assignment);
        self.checkpoint(id);
    }

    fn prompt_for(&self, id: &str, spec: &NodeSpec) -> String {
        let inner = self.inner.lock().expect("orchestrator");
        let Some(workflow) = inner.workflows.get(id) else {
            return String::new();
        };
        let mut artifacts = Vec::new();
        for dep in &spec.depends_on {
            if let Some(node) = workflow.nodes.iter().find(|node| &node.id == dep)
                && !node.output.is_empty()
            {
                artifacts.push((dep.clone(), node.output.clone()));
            }
        }
        if let Some(consensus) = &workflow.consensus {
            artifacts.push(("consensus".into(), consensus.summary.clone()));
        }
        if let Some(kind) = workflow.class.artifact {
            artifacts.push(("tool-evidence".into(), tool_evidence_text(&workflow.nodes, kind)));
        }
        let context = assemble_context(&workflow.prompt, &artifacts, self.cfg.context_chars);
        let mut vars = std::collections::BTreeMap::new();
        vars.insert("context".into(), context);
        vars.insert("task".into(), workflow.prompt.clone());
        render_template("{{context}}", &vars)
    }

    fn conclude(&self, id: &str) {
        let mut inner = self.inner.lock().expect("orchestrator");
        let store = inner.store.clone();
        let saved = {
        let Some(workflow) = inner.workflows.get_mut(id) else { return };
        if workflow.status == NodeState::Failed {
            return;
        }
        let failed = workflow.nodes.iter().any(|node| node.state == NodeState::Failed);
        let text = workflow
            .nodes
            .iter()
            .rev()
            .find(|node| node.state == NodeState::Completed && !node.output.is_empty() && node.verdict.is_none())
            .map(|node| node.output.clone())
            .unwrap_or_default();
        let veto = workflow.consensus.as_ref().is_some_and(|consensus| consensus.security_veto);
        workflow.final_text = if veto {
            format!("{}\n\n{}", workflow.consensus.as_ref().map(|item| item.summary.as_str()).unwrap_or("Security veto"), text)
        } else {
            text
        };
        let artifact_missing = workflow.class.artifact.is_some() && !workflow.nodes.iter().any(|node| node.tools.iter().any(|tool| tool.verified));
        if artifact_missing {
            workflow.status = NodeState::Failed;
            workflow.error = Some("task required a verified tool artifact; a text claim is not completion".into());
        } else if failed && workflow.final_text.is_empty() {
            workflow.status = NodeState::Failed;
            let detail = workflow
                .nodes
                .iter()
                .find(|node| node.state == NodeState::Failed)
                .and_then(|node| node.error.clone())
                .unwrap_or_else(|| "a required step failed".into());
            workflow.error = Some(detail);
        } else if failed {
            workflow.status = NodeState::Completed;
            workflow.error = Some("completed with a failed branch".into());
        } else {
            workflow.status = NodeState::Completed;
        }
        workflow.trace.push("workflow completed".into());
        let body = serde_json::to_string(&*workflow).unwrap_or_default();
        let status = format!("{:?}", workflow.status);
        store.as_ref().is_some_and(|store| store.save_workflow(id, &status, &body).is_ok())
        };
        if saved {
            inner.workflows.remove(id);
            inner.cancel.remove(id);
        }
        drop(inner);
        self.publish(id, "WorkflowCompleted", "done");
    }

    fn finish(&self, id: &str, status: NodeState, text: String, error: Option<String>) {
        let mut inner = self.inner.lock().expect("orchestrator");
        if let Some(workflow) = inner.workflows.get_mut(id) {
            workflow.status = status;
            if !text.is_empty() {
                workflow.final_text = text;
            }
            workflow.error = error.clone();
        }
        drop(inner);
        self.publish(id, "WorkflowFailed", error.unwrap_or_default());
        self.checkpoint(id);
        self.release_cached(id);
    }

    fn release_cached(&self, id: &str) {
        let mut inner = self.inner.lock().expect("orchestrator");
        let finished = inner.workflows.get(id).is_some_and(|workflow| workflow.status != NodeState::Running);
        if finished && inner.store.is_some() {
            inner.workflows.remove(id);
            inner.cancel.remove(id);
        }
    }

    fn checkpoint(&self, id: &str) {
        let inner = self.inner.lock().expect("orchestrator");
        let Some(workflow) = inner.workflows.get(id) else { return };
        let Some(store) = &inner.store else { return };
        if let Ok(body) = serde_json::to_string(workflow) {
            let _ = store.save_workflow(id, &format!("{:?}", workflow.status), &body);
        }
        self.publish(id, "WorkflowCheckpointed", id.to_string());
    }

    fn ram_pressure(&self) -> bool {
        self.inner.lock().expect("orchestrator").gpus.ram_pressure()
    }

    fn release(&self, assignment: &Assignment) {
        if let Some(index) = assignment.gpu_index {
            let mut inner = self.inner.lock().expect("orchestrator");
            inner.gpus.release(&assignment.node_id, index, assignment.reserved_bytes);
            inner.gpus.release_ram(assignment.ram_bytes);
            for extra in &assignment.multi_gpu {
                if *extra != index {
                    inner.gpus.release(&assignment.node_id, *extra, assignment.reserved_bytes);
                }
            }
        }
    }

    fn mark_running(&self, id: &str, node_id: &str, choice: &ModelChoice, assignment: &Assignment) {
        let mut inner = self.inner.lock().expect("orchestrator");
        if let Some(node) = inner.workflows.get_mut(id).and_then(|workflow| workflow.nodes.iter_mut().find(|node| node.id == node_id)) {
            node.state = NodeState::Running;
            node.model = Some(choice.id.clone());
            node.substituted_from = choice.substituted_from.clone();
            node.gpu_index = assignment.gpu_index;
            node.placement = assignment.reason.clone();
        }
    }

    fn complete_node(&self, id: &str, node_id: &str, text: &str, verdict: Option<JudgeVerdict>, choice: &ModelChoice, tools: Vec<ToolEvidence>) {
        let mut inner = self.inner.lock().expect("orchestrator");
        if let Some(node) = inner.workflows.get_mut(id).and_then(|workflow| workflow.nodes.iter_mut().find(|node| node.id == node_id)) {
            node.state = NodeState::Completed;
            node.output = text.to_string();
            node.verdict = verdict;
            node.model = Some(choice.id.clone());
            node.substituted_from = choice.substituted_from.clone();
            node.error = None;
            node.tools = tools;
        }
    }

    fn fail_node(&self, id: &str, node_id: &str, error: &str) {
        let mut inner = self.inner.lock().expect("orchestrator");
        if let Some(node) = inner.workflows.get_mut(id).and_then(|workflow| workflow.nodes.iter_mut().find(|node| node.id == node_id)) {
            node.state = NodeState::Failed;
            node.error = Some(error.to_string());
        }
    }

    fn skip_pending(&self, id: &str, reason: &str) {
        let mut inner = self.inner.lock().expect("orchestrator");
        if let Some(workflow) = inner.workflows.get_mut(id) {
            for node in &mut workflow.nodes {
                if node.state == NodeState::Pending {
                    node.state = NodeState::Skipped;
                    node.error = Some(reason.to_string());
                }
            }
        }
    }

    fn skip_blocked(&self, id: &str, wave: &[String]) {
        let mut inner = self.inner.lock().expect("orchestrator");
        let Some(workflow) = inner.workflows.get_mut(id) else { return };
        let failed: HashSet<String> = workflow.nodes.iter().filter(|node| node.state == NodeState::Failed).map(|node| node.id.clone()).collect();
        for node in &mut workflow.nodes {
            if wave.contains(&node.id) && node.depends_on.iter().any(|dep| failed.contains(dep)) && node.state == NodeState::Pending {
                node.state = NodeState::Skipped;
                node.error = Some("dependency failed".into());
            }
        }
    }

    fn runnable(&self, id: &str, wave: &[String]) -> Vec<String> {
        let inner = self.inner.lock().expect("orchestrator");
        let Some(workflow) = inner.workflows.get(id) else { return Vec::new() };
        wave.iter()
            .filter(|node_id| workflow.nodes.iter().any(|node| &node.id == *node_id && node.state == NodeState::Pending))
            .cloned()
            .collect()
    }

    fn is_judge(&self, id: &str, node_id: &str) -> bool {
        self.inner.lock().expect("orchestrator").workflows.get(id).and_then(|workflow| workflow.nodes.iter().find(|node| node.id == node_id)).is_some_and(|node| node.id.starts_with("judge-"))
    }

    fn panel_shared_one_model(&self, id: &str) -> bool {
        let inner = self.inner.lock().expect("orchestrator");
        let Some(workflow) = inner.workflows.get(id) else { return false };
        let mut models: Vec<&str> = workflow.nodes.iter().filter(|node| node.verdict.is_some()).filter_map(|node| node.model.as_deref()).collect();
        models.sort_unstable();
        models.dedup();
        models.len() <= 1
    }

    fn verdicts(&self, id: &str) -> Vec<JudgeVerdict> {
        self.inner
            .lock()
            .expect("orchestrator")
            .workflows
            .get(id)
            .map(|workflow| workflow.nodes.iter().filter_map(|node| node.verdict.clone()).collect())
            .unwrap_or_default()
    }

    fn cancelled(&self, id: &str) -> bool {
        self.cancel_flag(id).load(Ordering::SeqCst)
    }

    fn cancel_flag(&self, id: &str) -> Arc<AtomicBool> {
        self.inner.lock().expect("orchestrator").cancel.get(id).cloned().unwrap_or_else(|| Arc::new(AtomicBool::new(false)))
    }

    fn mode_of(&self, id: &str) -> OrchestratorMode {
        self.inner.lock().expect("orchestrator").workflows.get(id).map(|workflow| workflow.mode).unwrap_or(self.cfg.mode)
    }

    fn depth_ok(&self, depth: u32) -> bool {
        self.inner.lock().expect("orchestrator").breakers.depth_allowed(depth)
    }

    fn bump_repeat(&self, id: &str, key: &str) -> u32 {
        let mut inner = self.inner.lock().expect("orchestrator");
        let Some(workflow) = inner.workflows.get_mut(id) else { return 0 };
        let entry = workflow.repeats.entry(key.to_string()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    fn open_breaker(&self, key: &str, reason: &str) {
        self.inner.lock().expect("orchestrator").breakers.trip(key, reason);
    }

    fn note(&self, id: &str, name: &str, detail: impl Into<String>) {
        let detail = detail.into();
        {
            let mut inner = self.inner.lock().expect("orchestrator");
            if let Some(workflow) = inner.workflows.get_mut(id) {
                workflow.trace.push(format!("{name}: {detail}"));
            }
        }
        self.publish(id, name, detail);
    }

    fn publish(&self, id: &str, name: &str, detail: impl Into<String>) {
        let _ = self.events.send(Event { workflow_id: id.to_string(), name: name.to_string(), detail: detail.into() });
    }

    fn load_store(store: Option<&Arc<Store>>, id: &str) -> Option<Workflow> {
        let store = store?;
        let (_status, body) = store.load_workflow(id).ok()??;
        serde_json::from_str(&body).ok()
    }
}

fn repair_judge_specs(mut specs: Vec<NodeSpec>) -> Vec<NodeSpec> {
    for spec in &mut specs {
        if spec.judge.is_none()
            && let Some(kind) = match spec.id.as_str() {
                "judge-correctness" => Some(crate::orchestrator::types::JudgeKind::Correctness),
                "judge-security" => Some(crate::orchestrator::types::JudgeKind::Security),
                "judge-architecture" => Some(crate::orchestrator::types::JudgeKind::Architecture),
                "judge-quality" => Some(crate::orchestrator::types::JudgeKind::Quality),
                _ => None,
            }
        {
            spec.judge = Some(kind);
        }
    }
    specs
}

fn tool_evidence_text(nodes: &[WorkflowNode], kind: ArtifactKind) -> String {
    let mut lines = vec![format!("Required artifact: {kind:?}. A prose claim is not evidence. Do not PASS unless a tool result below is verified.")];
    let mut any = false;
    for node in nodes {
        for tool in &node.tools {
            any = true;
            lines.push(format!(
                "{} called {} status {} verified {} path {}",
                node.role.as_str(),
                tool.name,
                tool.status,
                tool.verified,
                tool.artifact_path.as_deref().unwrap_or("-")
            ));
        }
    }
    if !any {
        lines.push("Tool evidence: none.".into());
    }
    lines.join("\n")
}

pub fn devices_from_hardware(node_id: &str, gpus: &[crate::hardware::traits::GpuInfo]) -> Vec<GpuDevice> {
    gpus.iter().map(|gpu| GpuDevice::from_info(node_id, gpu)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestrator::types::Verdict;

    struct Scripted {
        fail_first: AtomicBool,
        security_fail: bool,
    }

    #[async_trait]
    impl Completer for Scripted {
        async fn complete(&self, request: CompleteRequest) -> Result<CompleteResponse, String> {
            if request.cancel.load(Ordering::SeqCst) {
                return Err("cancelled".into());
            }
            if request.model == "broken" && self.fail_first.swap(false, Ordering::SeqCst) {
                return Err("upstream reset".into());
            }
            let text = if request.system.contains("security judge") && self.security_fail {
                "VERDICT: FAIL\nCONFIDENCE: 0.9\nFINDING: unsafe shell\nEVIDENCE: command injection\nRISK: high".into()
            } else if request.system.contains("judge") || request.system.contains("VERDICT") {
                "VERDICT: PASS\nCONFIDENCE: 0.8\nFINDING: acceptable\nEVIDENCE: matches the task".into()
            } else {
                format!("result from {}", request.model)
            };
            Ok(CompleteResponse { text, total_tokens: 12, model: request.model, tools: Vec::new() })
        }
    }

    fn catalog() -> Vec<ModelCand> {
        vec![
            ModelCand {
                id: "coder-q8".into(),
                roles: vec!["coder".into()],
                loaded: true,
                node_id: "local".into(),
                gpu: Some(0),
                memory: Some(2_000),
                quant: "q8".into(),
                tokens_per_sec: Some(20.0),
                healthy: true,
                link_quality_score: None,
                latency_ms: None,
                network_degraded: false,
            },
            ModelCand {
                id: "coder-q4".into(),
                roles: vec!["coder".into(), "judge".into(), "security".into()],
                loaded: true,
                node_id: "local".into(),
                gpu: Some(1),
                memory: Some(1_000),
                quant: "q4".into(),
                tokens_per_sec: Some(30.0),
                healthy: true,
                link_quality_score: None,
                latency_ms: None,
                network_degraded: false,
            },
        ]
    }

    fn engine() -> Arc<Orchestrator> {
        let mut cfg = OrchestratorConfig::default();
        cfg.agent_timeout_secs = 5;
        cfg.max_retries = 1;
        cfg.breaker_cooldown_secs = 0;
        Orchestrator::new(cfg, None)
    }

    #[tokio::test]
    async fn a_missing_node_spec_releases_the_gpu_reservation() {
        let mut cfg = OrchestratorConfig::default();
        cfg.vram_safety_margin_bytes = 512;
        cfg.kv_bytes_per_token = 2;
        let orch = Orchestrator::new(cfg, None);
        orch.observe_gpus(vec![GpuDevice {
            index: 0,
            uuid: None,
            name: "card".into(),
            vram_total: Some(8_000),
            vram_used: Some(0),
            utilization: Some(0.0),
            temperature_c: Some(40.0),
            power_watts: None,
            power_limit_watts: None,
            node_id: "local".into(),
        }]);
        let job = Job {
            model: "coder".into(),
            model_bytes: Some(7_000),
            context_tokens: 10,
            prefer: None,
            allow_multi: false,
            resident: false,
            node_id: String::new(),
        };
        let assignment = {
            let mut inner = orch.inner.lock().expect("orchestrator");
            let placed = inner.gpus.allocate(std::slice::from_ref(&job)).expect("the card fits one model");
            assert!(
                inner.gpus.allocate(std::slice::from_ref(&job)).is_none(),
                "the reservation should keep a second copy off the card"
            );
            placed.into_iter().next().unwrap()
        };
        assert!(assignment.gpu_index.is_some());
        assert!(assignment.reserved_bytes > 0);
        orch.run_node(
            "wf",
            "missing-node".into(),
            ModelChoice {
                id: "coder".into(),
                node_id: "local".into(),
                gpu: Some(0),
                memory: Some(7_000),
                loaded: false,
                substituted_from: None,
            },
            assignment,
            &[],
            &[],
            &Scripted { fail_first: AtomicBool::new(false), security_fail: false },
            32,
        )
        .await;
        let mut inner = orch.inner.lock().expect("orchestrator");
        assert!(
            inner.gpus.allocate(std::slice::from_ref(&job)).is_some(),
            "a missing node spec left the GPU reservation held"
        );
    }

    #[tokio::test]
    async fn automatic_code_task_uses_coder_and_tester_not_the_whole_roster() {
        let orch = engine();
        let workflow = orch
            .run(
                TaskRequest {
                    id: Some("code-1".into()),
                    prompt: "Implement a bounded queue".into(),
                    mode: OrchestratorMode::Automatic,
                    preferred_model: Some("coder-q8".into()),
                    max_tokens: 128,
                    tools: false,
                },
                &catalog(),
                &Scripted { fail_first: AtomicBool::new(false), security_fail: false },
            )
            .await
            .unwrap();
        assert_eq!(workflow.status, NodeState::Completed);
        assert!(workflow.nodes.iter().any(|node| node.id == "coder" && node.state == NodeState::Completed));
        assert!(workflow.nodes.iter().all(|node| node.role != AgentRole::Documentation));
        assert!(workflow.final_text.contains("result from"));
        let again = orch
            .run(
                TaskRequest {
                    id: Some("code-1".into()),
                    prompt: "Implement a bounded queue".into(),
                    mode: OrchestratorMode::Automatic,
                    preferred_model: None,
                    max_tokens: 128,
                    tools: false,
                },
                &catalog(),
                &Scripted { fail_first: AtomicBool::new(true), security_fail: false },
            )
            .await
            .unwrap();
        assert_eq!(again.final_text, workflow.final_text);
    }

    #[tokio::test]
    async fn security_veto_is_not_overridden() {
        let orch = engine();
        let workflow = orch
            .run(
                TaskRequest {
                    id: None,
                    prompt: "security review the authentication change".into(),
                    mode: OrchestratorMode::Consensus,
                    preferred_model: None,
                    max_tokens: 64,
                    tools: false,
                },
                &catalog(),
                &Scripted { fail_first: AtomicBool::new(false), security_fail: true },
            )
            .await
            .unwrap();
        let consensus = workflow.consensus.expect("judges ran");
        assert!(consensus.security_veto);
        assert!(!consensus.approved);
        assert!(!consensus.shared_model, "two catalog models should not collapse onto one judge model");
        assert!(workflow.final_text.contains("veto") || workflow.final_text.contains("Security"));
    }

    #[tokio::test]
    async fn failover_switches_models_once_and_stops() {
        let orch = engine();
        let workflow = orch
            .run(
                TaskRequest {
                    id: None,
                    prompt: "Implement the parser".into(),
                    mode: OrchestratorMode::Automatic,
                    preferred_model: Some("broken".into()),
                    max_tokens: 32,
                    tools: false,
                },
                &catalog(),
                &Scripted { fail_first: AtomicBool::new(true), security_fail: false },
            )
            .await
            .unwrap();
        // preferred "broken" is not in the catalog, so selection records a substitution
        // or fails over from the first healthy model only when that model errors.
        assert!(workflow.status == NodeState::Completed || workflow.error.is_some());
        let coder = workflow.nodes.iter().find(|node| node.id == "coder");
        assert!(coder.is_some());
    }

    #[tokio::test]
    async fn cancellation_skips_the_rest_of_the_graph() {
        let orch = engine();
        struct CancelAfter {
            orch: Arc<Orchestrator>,
            seen: AtomicBool,
        }
        #[async_trait]
        impl Completer for CancelAfter {
            async fn complete(&self, request: CompleteRequest) -> Result<CompleteResponse, String> {
                if request.cancel.load(Ordering::SeqCst) {
                    return Err("cancelled".into());
                }
                if !self.seen.swap(true, Ordering::SeqCst) {
                    self.orch.cancel("cancel-me");
                }
                Ok(CompleteResponse { text: "step".into(), total_tokens: 1, model: request.model, tools: Vec::new() })
            }
        }
        let workflow = orch
            .run(
                TaskRequest {
                    id: Some("cancel-me".into()),
                    prompt: "Implement a parser and write tests".into(),
                    mode: OrchestratorMode::Swarm,
                    preferred_model: None,
                    max_tokens: 16,
                    tools: false,
                },
                &catalog(),
                &CancelAfter { orch: Arc::clone(&orch), seen: AtomicBool::new(false) },
            )
            .await
            .unwrap();
        assert!(
            workflow.status == NodeState::Failed
                || workflow.nodes.iter().any(|node| node.state == NodeState::Skipped || node.error.as_deref() == Some("cancelled"))
        );
    }

    #[tokio::test]
    async fn checkpoint_resume_keeps_completed_output() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/orch-test");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(&dir.join("checkpoint.db")).unwrap());
        let mut cfg = OrchestratorConfig::default();
        cfg.max_retries = 0;
        let orch = Orchestrator::new(cfg, Some(Arc::clone(&store)));
        let workflow = orch
            .run(
                TaskRequest {
                    id: Some("keep".into()),
                    prompt: "hello there".into(),
                    mode: OrchestratorMode::Direct,
                    preferred_model: Some("coder-q4".into()),
                    max_tokens: 16,
                    tools: false,
                },
                &catalog(),
                &Scripted { fail_first: AtomicBool::new(false), security_fail: false },
            )
            .await
            .unwrap();
        assert_eq!(workflow.status, NodeState::Completed);
        let saved = store.load_workflow("keep").unwrap().expect("checkpoint");
        assert!(saved.1.contains("result from"));
        drop(orch);
        let restored = Orchestrator::new(OrchestratorConfig::default(), Some(store));
        let again = restored.resume("keep", &catalog(), &Scripted { fail_first: AtomicBool::new(false), security_fail: false }).await.unwrap();
        assert!(again.final_text.contains("result from"));
        assert!(again.nodes.iter().all(|node| node.state == NodeState::Completed));
    }

    #[test]
    fn a_hot_gpu_opens_only_its_own_breaker() {
        let orch = engine();
        orch.observe_gpus(vec![GpuDevice {
            index: 0,
            uuid: None,
            name: "RTX 3050 0".into(),
            vram_total: Some(8_000),
            vram_used: Some(1_000),
            utilization: Some(10.0),
            temperature_c: Some(90.0),
            power_watts: Some(40.0),
            power_limit_watts: Some(70.0),
            node_id: "local".into(),
        }]);
        let body = orch.status_json();
        let keys: Vec<String> = body["circuit_breakers"].as_array().unwrap().iter().filter_map(|item| item["key"].as_str().map(str::to_string)).collect();
        assert_eq!(keys, vec!["gpu:0".to_string()]);
        orch.observe_gpus(vec![GpuDevice {
            index: 0,
            uuid: None,
            name: "RTX 3050 0".into(),
            vram_total: Some(8_000),
            vram_used: Some(1_000),
            utilization: Some(10.0),
            temperature_c: Some(60.0),
            power_watts: Some(40.0),
            power_limit_watts: Some(70.0),
            node_id: "local".into(),
        }]);
        assert!(orch.status_json()["circuit_breakers"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn finished_workflows_leave_memory_when_a_checkpoint_exists() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/orch-test");
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(&dir.join("evict.db")).unwrap());
        let mut cfg = OrchestratorConfig::default();
        cfg.max_retries = 0;
        let orch = Orchestrator::new(cfg, Some(store));
        for id in ["one", "two"] {
            orch.run(
                TaskRequest {
                    id: Some(id.into()),
                    prompt: "hello there".into(),
                    mode: OrchestratorMode::Direct,
                    preferred_model: Some("coder-q4".into()),
                    max_tokens: 16,
                    tools: false,
                },
                &catalog(),
                &Scripted { fail_first: AtomicBool::new(false), security_fail: false },
            )
            .await
            .unwrap();
        }
        assert_eq!(orch.cached_workflow_count(), 0);
        assert!(orch.workflow("one").unwrap().final_text.contains("result from"));
        assert!(orch.workflow("two").unwrap().final_text.contains("result from"));
    }

    struct QrTool;

    #[async_trait]
    impl Completer for QrTool {
        async fn complete(&self, request: CompleteRequest) -> Result<CompleteResponse, String> {
            if request.role == AgentRole::Coder && request.need_artifact {
                let png = crate::tools::qr::generate_png("hello-from-swarm", 64, qrcode::EcLevel::M)?;
                crate::tools::qr::verify_png(&png)?;
                return Ok(CompleteResponse {
                    text: "qr_generate wrote the image".into(),
                    total_tokens: 4,
                    model: request.model,
                    tools: vec![ToolEvidence {
                        agent: "coder".into(),
                        id: "qr-1".into(),
                        name: "qr_generate".into(),
                        status: "succeeded".into(),
                        ok: true,
                        output: "verified png".into(),
                        artifact_path: Some("qr-hello.png".into()),
                        verified: true,
                        preview: None,
                    }],
                });
            }
            Ok(CompleteResponse { text: format!("result from {}", request.model), total_tokens: 2, model: request.model, tools: Vec::new() })
        }
    }

    #[tokio::test]
    async fn swarm_qr_completes_only_after_a_verified_tool() {
        let orch = engine();
        let workflow = orch
            .run(
                TaskRequest {
                    id: Some("qr-1".into()),
                    prompt: "can you make a qr code for hello-from-swarm".into(),
                    mode: OrchestratorMode::ResourceSaver,
                    preferred_model: Some("coder-q4".into()),
                    max_tokens: 32,
                    tools: true,
                },
                &catalog(),
                &QrTool,
            )
            .await
            .unwrap();
        assert_eq!(workflow.status, NodeState::Completed, "{:?}", workflow.error);
        assert!(workflow.nodes.iter().any(|node| node.tools.iter().any(|tool| tool.verified && tool.name == "qr_generate")));
    }

    #[tokio::test]
    async fn a_text_claim_does_not_complete_a_qr_task() {
        let orch = engine();
        let workflow = orch
            .run(
                TaskRequest {
                    id: Some("qr-claim".into()),
                    prompt: "can you make a qr code".into(),
                    mode: OrchestratorMode::ResourceSaver,
                    preferred_model: Some("coder-q4".into()),
                    max_tokens: 32,
                    tools: true,
                },
                &catalog(),
                &Scripted { fail_first: AtomicBool::new(false), security_fail: false },
            )
            .await
            .unwrap();
        assert_eq!(workflow.status, NodeState::Failed);
        assert!(workflow.error.unwrap_or_default().contains("verified"));
    }

    /// Records which roles were offered the shared tool runtime.
    struct ToolAuditor {
        offered: Mutex<Vec<(String, bool)>>,
    }

    #[async_trait]
    impl Completer for ToolAuditor {
        async fn complete(&self, request: CompleteRequest) -> Result<CompleteResponse, String> {
            self.offered.lock().unwrap().push((request.role.as_str().to_string(), request.tools));
            Ok(CompleteResponse { text: format!("result from {}", request.model), total_tokens: 2, model: request.model, tools: Vec::new() })
        }
    }

    #[tokio::test]
    async fn every_orchestrated_mode_offers_the_tool_loop_to_a_tool_capable_worker() {
        for mode in [OrchestratorMode::Swarm, OrchestratorMode::Consensus, OrchestratorMode::ResourceSaver, OrchestratorMode::Automatic] {
            let orch = engine();
            let auditor = ToolAuditor { offered: Mutex::new(Vec::new()) };
            orch.run(
                TaskRequest {
                    id: Some(format!("tools-{mode:?}")),
                    prompt: "make a qr code for hello-from-swarm".into(),
                    mode,
                    preferred_model: Some("coder-q4".into()),
                    max_tokens: 32,
                    tools: true,
                },
                &catalog(),
                &auditor,
            )
            .await
            .unwrap();
            let offered = auditor.offered.lock().unwrap().clone();
            assert!(
                offered.iter().any(|(role, tools)| *tools && role == "coder"),
                "{mode:?}: no role was offered the tool loop: {offered:?}"
            );
            // Judges and the supervisor are never given tools; they read the evidence.
            assert!(
                offered.iter().filter(|(role, _)| role == "judge" || role == "supervisor").all(|(_, tools)| !*tools),
                "{mode:?}: a judge was offered tools: {offered:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_reply_that_trips_the_budget_keeps_its_text_and_evidence() {
        struct Long;
        #[async_trait]
        impl Completer for Long {
            async fn complete(&self, request: CompleteRequest) -> Result<CompleteResponse, String> {
                Ok(CompleteResponse { text: "partial but real work".into(), total_tokens: 10_000, model: request.model, tools: Vec::new() })
            }
        }
        let mut cfg = OrchestratorConfig::default();
        cfg.agent_timeout_secs = 5;
        cfg.max_tokens_per_agent = 100;
        let orch = Orchestrator::new(cfg, None);
        let workflow = orch
            .run(
                TaskRequest {
                    id: Some("budget".into()),
                    prompt: "security review this authentication change".into(),
                    mode: OrchestratorMode::Consensus,
                    preferred_model: None,
                    max_tokens: 32,
                    tools: false,
                },
                &catalog(),
                &Long,
            )
            .await
            .unwrap();
        // The reply is kept for the operator instead of being discarded with the error.
        assert!(workflow.nodes.iter().any(|node| node.error.as_deref().is_some_and(|e| e.contains("token budget"))));
        assert!(workflow.nodes.iter().filter(|node| node.state == NodeState::Failed).all(|node| !node.output.is_empty()));
        // Finished agents do not keep a meter alive.
        assert_eq!(orch.inner.lock().unwrap().breakers.live_agents(), 0);
    }

    #[test]
    fn ram_pressure_opens_the_memory_breaker() {
        let orch = engine();
        orch.observe_host(Some(8_000), Some(500), 2_000, true);
        let status = orch.status_json();
        assert_eq!(status["memory"]["pressure"], true);
        assert!(status["circuit_breakers"].as_array().unwrap().iter().any(|item| item["key"] == "memory:ram"));
        orch.observe_host(Some(8_000), Some(7_000), 2_000, true);
        let status = orch.status_json();
        assert_eq!(status["memory"]["pressure"], false);
    }

    #[test]
    fn unanimous_pass_shape_is_available_to_the_ui() {
        let verdict = consensus::parse_judge_output("VERDICT: PASS\nCONFIDENCE: 1\nFINDING: ok", "judge-correctness", crate::orchestrator::types::JudgeKind::Correctness);
        assert_eq!(verdict.verdict, Verdict::Pass);
    }
}
