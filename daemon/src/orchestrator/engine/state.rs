//! Orchestrator state models, workflow mutation helpers, and hardware adaptation.

use super::Orchestrator;
use crate::config::OrchestratorMode;
use crate::orchestrator::breaker::Breakers;
use crate::orchestrator::consensus::{Consensus, JudgeVerdict};
use crate::orchestrator::gpu::{Assignment, GpuDevice, GpuScheduler};
use crate::orchestrator::plan::{assemble_context, render_template};
use crate::orchestrator::select::ModelChoice;
use crate::orchestrator::types::{AgentRole, ArtifactKind, Class, NodeSpec, NodeState};
use crate::store::Store;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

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

pub(super) struct Inner {
    pub(super) workflows: HashMap<String, Workflow>,
    pub(super) cancel: HashMap<String, Arc<AtomicBool>>,
    pub(super) breakers: Breakers,
    pub(super) gpus: GpuScheduler,
    pub(super) store: Option<Arc<Store>>,
}

impl Orchestrator {
    pub(super) fn prompt_for(&self, id: &str, spec: &NodeSpec) -> String {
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

    pub(super) fn conclude(&self, id: &str) {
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

    pub(super) fn finish(&self, id: &str, status: NodeState, text: String, error: Option<String>) {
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

    pub(super) fn release_cached(&self, id: &str) {
        let mut inner = self.inner.lock().expect("orchestrator");
        let finished = inner.workflows.get(id).is_some_and(|workflow| workflow.status != NodeState::Running);
        if finished && inner.store.is_some() {
            inner.workflows.remove(id);
            inner.cancel.remove(id);
        }
    }

    pub(super) fn checkpoint(&self, id: &str) {
        let inner = self.inner.lock().expect("orchestrator");
        let Some(workflow) = inner.workflows.get(id) else { return };
        let Some(store) = &inner.store else { return };
        if let Ok(body) = serde_json::to_string(workflow) {
            let _ = store.save_workflow(id, &format!("{:?}", workflow.status), &body);
        }
        self.publish(id, "WorkflowCheckpointed", id.to_string());
    }

    pub(super) fn ram_pressure(&self) -> bool {
        self.inner.lock().expect("orchestrator").gpus.ram_pressure()
    }

    pub(super) fn release(&self, assignment: &Assignment) {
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

    pub(super) fn mark_running(&self, id: &str, node_id: &str, choice: &ModelChoice, assignment: &Assignment) {
        let mut inner = self.inner.lock().expect("orchestrator");
        if let Some(node) = inner.workflows.get_mut(id).and_then(|workflow| workflow.nodes.iter_mut().find(|node| node.id == node_id)) {
            node.state = NodeState::Running;
            node.model = Some(choice.id.clone());
            node.substituted_from = choice.substituted_from.clone();
            node.gpu_index = assignment.gpu_index;
            node.placement = assignment.reason.clone();
        }
    }

    pub(super) fn complete_node(&self, id: &str, node_id: &str, text: &str, verdict: Option<JudgeVerdict>, choice: &ModelChoice, tools: Vec<ToolEvidence>) {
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

    pub(super) fn fail_node(&self, id: &str, node_id: &str, error: &str) {
        let mut inner = self.inner.lock().expect("orchestrator");
        if let Some(node) = inner.workflows.get_mut(id).and_then(|workflow| workflow.nodes.iter_mut().find(|node| node.id == node_id)) {
            node.state = NodeState::Failed;
            node.error = Some(error.to_string());
        }
    }

    pub(super) fn skip_pending(&self, id: &str, reason: &str) {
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

    pub(super) fn skip_blocked(&self, id: &str, wave: &[String]) {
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

    pub(super) fn runnable(&self, id: &str, wave: &[String]) -> Vec<String> {
        let inner = self.inner.lock().expect("orchestrator");
        let Some(workflow) = inner.workflows.get(id) else { return Vec::new() };
        wave.iter()
            .filter(|node_id| workflow.nodes.iter().any(|node| &node.id == *node_id && node.state == NodeState::Pending))
            .cloned()
            .collect()
    }

    pub(super) fn is_judge(&self, id: &str, node_id: &str) -> bool {
        self.inner.lock().expect("orchestrator").workflows.get(id).and_then(|workflow| workflow.nodes.iter().find(|node| node.id == node_id)).is_some_and(|node| node.id.starts_with("judge-"))
    }

    pub(super) fn panel_shared_one_model(&self, id: &str) -> bool {
        let inner = self.inner.lock().expect("orchestrator");
        let Some(workflow) = inner.workflows.get(id) else { return false };
        let mut models: Vec<&str> = workflow.nodes.iter().filter(|node| node.verdict.is_some()).filter_map(|node| node.model.as_deref()).collect();
        models.sort_unstable();
        models.dedup();
        models.len() <= 1
    }

    pub(super) fn verdicts(&self, id: &str) -> Vec<JudgeVerdict> {
        self.inner
            .lock()
            .expect("orchestrator")
            .workflows
            .get(id)
            .map(|workflow| workflow.nodes.iter().filter_map(|node| node.verdict.clone()).collect())
            .unwrap_or_default()
    }

    pub(super) fn cancelled(&self, id: &str) -> bool {
        self.cancel_flag(id).load(Ordering::SeqCst)
    }

    pub(super) fn cancel_flag(&self, id: &str) -> Arc<AtomicBool> {
        self.inner.lock().expect("orchestrator").cancel.get(id).cloned().unwrap_or_else(|| Arc::new(AtomicBool::new(false)))
    }

    pub(super) fn mode_of(&self, id: &str) -> OrchestratorMode {
        self.inner.lock().expect("orchestrator").workflows.get(id).map(|workflow| workflow.mode).unwrap_or(self.cfg.mode)
    }

    pub(super) fn depth_ok(&self, depth: u32) -> bool {
        self.inner.lock().expect("orchestrator").breakers.depth_allowed(depth)
    }

    pub(super) fn bump_repeat(&self, id: &str, key: &str) -> u32 {
        let mut inner = self.inner.lock().expect("orchestrator");
        let Some(workflow) = inner.workflows.get_mut(id) else { return 0 };
        let entry = workflow.repeats.entry(key.to_string()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    pub(super) fn open_breaker(&self, key: &str, reason: &str) {
        self.inner.lock().expect("orchestrator").breakers.trip(key, reason);
    }

    pub(super) fn note(&self, id: &str, name: &str, detail: impl Into<String>) {
        let detail = detail.into();
        {
            let mut inner = self.inner.lock().expect("orchestrator");
            if let Some(workflow) = inner.workflows.get_mut(id) {
                workflow.trace.push(format!("{name}: {detail}"));
            }
        }
        self.publish(id, name, detail);
    }

    pub(super) fn publish(&self, id: &str, name: &str, detail: impl Into<String>) {
        let _ = self.events.send(Event { workflow_id: id.to_string(), name: name.to_string(), detail: detail.into() });
    }

    pub(super) fn load_store(store: Option<&Arc<Store>>, id: &str) -> Option<Workflow> {
        let store = store?;
        let (_status, body) = store.load_workflow(id).ok()??;
        serde_json::from_str(&body).ok()
    }
}

pub(super) fn repair_judge_specs(mut specs: Vec<NodeSpec>) -> Vec<NodeSpec> {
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

