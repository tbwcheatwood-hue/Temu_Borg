//! Wave scheduler, judge rounds, GPU-aware failover execution, and node runs.

use super::state::{Completer, CompleteRequest};
use super::Orchestrator;
use crate::config::OrchestratorMode;
use crate::orchestrator::breaker::{BreakerState, Breakers};
use crate::orchestrator::consensus;
use crate::orchestrator::gpu::{Assignment, Job};
use crate::orchestrator::plan::{self, role_prompt};
use crate::orchestrator::select::{self, ModelCand, ModelChoice};
use crate::orchestrator::types::{AgentRole, NodeSpec, NodeState};
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

impl Orchestrator {
    pub(super) async fn execute(&self, id: &str, specs: &[NodeSpec], catalog: &[ModelCand], completer: &dyn Completer, preferred: Option<&str>, max_tokens: u32) {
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
                let fresh = select::select_for_turn(role, prefer, catalog, &used_in_wave, saver);
                fresh.or_else(|| select::select_for_turn(role, prefer, catalog, &HashSet::new(), saver))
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
    pub(super) async fn run_node(&self, id: &str, node_id: String, mut choice: ModelChoice, assignment: Assignment, specs: &[NodeSpec], catalog: &[ModelCand], completer: &dyn Completer, max_tokens: u32) {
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
            // `complete` only returns here when the peer failed before any text.
            // The gateway completer already tried the next healthy node.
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

}
