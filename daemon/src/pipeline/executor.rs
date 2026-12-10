//! Multi-agent pipeline executor with Sticky KV-Cache Affinity,
//! bounded critique loops, parallel fan-out, and cross-node MCP tool calls.

use crate::control::SwarmControl;
use crate::control::swarm_broker::NodeClient;
use crate::data::routing::{RouteOptions, RouteTarget, Router};
use crate::data::streaming::ProxyClient;
use crate::identity::NodeId;
use crate::mcp::distributed::{PermissionTier, SwarmToolRouter};
use crate::pipeline::preflight::run_preflight;
use crate::pipeline::schema::{
    PipelineContext, PipelineEvent, PipelineSpec, PipelineStep, StageArtifact, StageSpec,
    ToolTraceEntry, clip_str,
};
use crate::registry::LoadState;
use async_trait::async_trait;
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinSet;

#[derive(Debug, Clone)]
pub struct StageCompletionOutput {
    pub text: String,
    pub tool_calls: Vec<(String, Value)>,
}

/// Pluggable stage completion backend (gateway HTTP proxy in production; mockable in tests).
#[async_trait]
pub trait StageCompleter: Send + Sync {
    async fn complete_stage(
        &self,
        target: &RouteTarget,
        model: &str,
        messages: &[Value],
        max_tokens: u64,
        timeout: Duration,
        on_chunk: mpsc::UnboundedSender<String>,
    ) -> Result<StageCompletionOutput, String>;
}

pub struct GatewayStageCompleter {
    pub swarm: Arc<SwarmControl>,
    pub proxy: Arc<ProxyClient>,
    pub node_client: Arc<NodeClient>,
}

#[async_trait]
impl StageCompleter for GatewayStageCompleter {
    async fn complete_stage(
        &self,
        target: &RouteTarget,
        model: &str,
        messages: &[Value],
        max_tokens: u64,
        timeout: Duration,
        on_chunk: mpsc::UnboundedSender<String>,
    ) -> Result<StageCompletionOutput, String> {
        let req = json!({
            "model": model,
            "messages": messages,
            "max_tokens": max_tokens,
            "stream": true
        });
        let connect_fut = async {
            if target.via_gateway {
                self.proxy
                    .stream_chat_completion_via(target, &req, &self.swarm, &self.node_client)
                    .await
            } else {
                self.proxy
                    .stream_chat_completion_reporting(target, &req, &self.swarm)
                    .await
            }
        };

        tokio::time::timeout(timeout, async {
            let body = connect_fut.await.map_err(|e| e.to_string())?;
            let mut stream = body.into_data_stream();
            let mut sse_buf = Vec::<u8>::new();
            let mut raw_fallback = Vec::<u8>::new();
            let mut saw_sse = false;
            let mut text = String::new();
            let mut tc_acc: BTreeMap<usize, (String, String)> = BTreeMap::new();

            while let Some(chunk_res) = stream.next().await {
                let bytes = chunk_res.map_err(|e| format!("upstream stream error: {e}"))?;
                if !saw_sse && raw_fallback.len() < 4 * 1024 * 1024 {
                    raw_fallback.extend_from_slice(&bytes);
                }
                sse_buf.extend_from_slice(&bytes);
                while let Some(pos) = sse_buf.iter().position(|&b| b == b'\n') {
                    let line_bytes: Vec<u8> = sse_buf.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&line_bytes);
                    process_sse_line(&line, &mut saw_sse, &mut text, &mut tc_acc, &on_chunk);
                }
            }
            if !sse_buf.is_empty() {
                let line = String::from_utf8_lossy(&sse_buf);
                process_sse_line(&line, &mut saw_sse, &mut text, &mut tc_acc, &on_chunk);
            }

            if !saw_sse
                && !raw_fallback.is_empty()
                && let Ok(resp) = serde_json::from_slice::<Value>(&raw_fallback)
            {
                let msg = &resp["choices"][0]["message"];
                if let Some(content) = msg.get("content").and_then(|c| c.as_str()) {
                    text = content.to_string();
                    if !text.is_empty() {
                        let _ = on_chunk.send(text.clone());
                    }
                }
                if let Some(arr) = msg.get("tool_calls").and_then(|v| v.as_array()) {
                    for (idx, tc) in arr.iter().enumerate() {
                        if let Some(func) = tc.get("function")
                            && let Some(name) = func.get("name").and_then(|v| v.as_str())
                        {
                            let args_str = match func.get("arguments") {
                                Some(Value::String(s)) => s.clone(),
                                Some(v) => v.to_string(),
                                None => "{}".into(),
                            };
                            tc_acc.insert(idx, (name.to_string(), args_str));
                        }
                    }
                }
            }

            let tool_calls = tc_acc
                .into_values()
                .filter(|(name, _)| !name.is_empty())
                .map(|(name, raw_args)| {
                    let args_val = serde_json::from_str(&raw_args).unwrap_or_else(|_| {
                        if raw_args.is_empty() {
                            json!({})
                        } else {
                            json!({ "raw": raw_args })
                        }
                    });
                    (name, args_val)
                })
                .collect();

            Ok(StageCompletionOutput { text, tool_calls })
        })
        .await
        .map_err(|_| format!("stage timed out after {}ms", timeout.as_millis()))?
    }
}

fn process_sse_line(
    line: &str,
    saw_sse: &mut bool,
    text: &mut String,
    tc_acc: &mut BTreeMap<usize, (String, String)>,
    on_chunk: &mpsc::UnboundedSender<String>,
) {
    let trimmed = line.trim();
    let Some(payload) = trimmed.strip_prefix("data:") else {
        return;
    };
    *saw_sse = true;
    let data = payload.trim();
    if data == "[DONE]" || data.is_empty() {
        return;
    }
    let Ok(ev) = serde_json::from_str::<Value>(data) else {
        return;
    };
    let choice = &ev["choices"][0];
    if let Some(delta_text) = choice["delta"]["content"].as_str()
        && !delta_text.is_empty()
    {
        text.push_str(delta_text);
        let _ = on_chunk.send(delta_text.to_string());
    } else if let Some(msg_text) = choice["message"]["content"].as_str()
        && !msg_text.is_empty()
        && text.is_empty()
    {
        text.push_str(msg_text);
        let _ = on_chunk.send(msg_text.to_string());
    }
    if let Some(arr) = choice["delta"]["tool_calls"].as_array() {
        for (pos, tc) in arr.iter().enumerate() {
            let idx = tc
                .get("index")
                .and_then(|v| v.as_u64())
                .map(|u| u as usize)
                .unwrap_or(pos);
            let entry = tc_acc.entry(idx).or_default();
            if let Some(func) = tc.get("function") {
                if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
                    entry.0.push_str(name);
                }
                if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
                    entry.1.push_str(args);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PipelineRunSnapshot {
    pub run_id: String,
    pub name: String,
    pub status: String,
    pub loop_limit_reached: bool,
    pub context: PipelineContext,
    pub events: Vec<PipelineEvent>,
}

struct PipelineRunRecord {
    snapshot: RwLock<PipelineRunSnapshot>,
    tx: broadcast::Sender<PipelineEvent>,
    stage_nodes: std::sync::Mutex<HashMap<String, String>>,
    last_stage_node: std::sync::Mutex<Option<String>>,
}

/// Stable 32-hex trace id for one pipeline run.
fn pipeline_trace_id(run_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(run_id.as_bytes());
    hex::encode(&digest[..16])
}

fn pipeline_span_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

pub struct PipelineExecutor {
    swarm: Arc<SwarmControl>,
    router: Arc<Router>,
    mcp_router: Arc<SwarmToolRouter>,
    completer: Arc<dyn StageCompleter>,
    runs: RwLock<HashMap<String, Arc<PipelineRunRecord>>>,
}

impl PipelineExecutor {
    pub fn new(
        swarm: Arc<SwarmControl>,
        router: Arc<Router>,
        proxy: Arc<ProxyClient>,
        node_client: Arc<NodeClient>,
        mcp_router: Arc<SwarmToolRouter>,
    ) -> Self {
        let completer: Arc<dyn StageCompleter> = Arc::new(GatewayStageCompleter {
            swarm: Arc::clone(&swarm),
            proxy,
            node_client,
        });
        Self::with_completer(swarm, router, mcp_router, completer)
    }

    pub fn with_completer(
        swarm: Arc<SwarmControl>,
        router: Arc<Router>,
        mcp_router: Arc<SwarmToolRouter>,
        completer: Arc<dyn StageCompleter>,
    ) -> Self {
        Self {
            swarm,
            router,
            mcp_router,
            completer,
            runs: RwLock::new(HashMap::new()),
        }
    }

    /// Number of runs that are still executing. Used by the role guard.
    pub fn active_runs(&self) -> usize {
        self.runs
            .read()
            .unwrap()
            .values()
            .filter(|run| run.snapshot.read().unwrap().status == "running")
            .count()
    }

    pub fn start_run(
        self: &Arc<Self>,
        spec: PipelineSpec,
        goal: String,
    ) -> Result<(String, broadcast::Receiver<PipelineEvent>), String> {
        // A worker node keeps its gateway, telemetry, local MCP host and
        // terminals, but it does not execute coordinator-dispatched work.
        if !self.swarm.is_coordinator() {
            return Err(
                "node is in worker mode; coordinator pipeline execution is paused".to_string(),
            );
        }
        // A draining node is handing off: accept no new coordinator work while
        // its running jobs settle.
        if self
            .swarm
            .node_info(&self.swarm.identity())
            .is_some_and(|node| node.draining)
        {
            return Err(
                "node is draining for a coordinator handoff; new pipeline runs are paused"
                    .to_string(),
            );
        }
        let run_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = broadcast::channel(256);
        let initial_ctx = PipelineContext {
            goal,
            ..Default::default()
        };
        let record = Arc::new(PipelineRunRecord {
            snapshot: RwLock::new(PipelineRunSnapshot {
                run_id: run_id.clone(),
                name: spec.name.clone(),
                status: "running".into(),
                loop_limit_reached: false,
                context: initial_ctx,
                events: Vec::new(),
            }),
            tx: tx.clone(),
            stage_nodes: std::sync::Mutex::new(HashMap::new()),
            last_stage_node: std::sync::Mutex::new(None),
        });
        {
            let mut runs = self.runs.write().unwrap();
            runs.insert(run_id.clone(), Arc::clone(&record));
            if runs.len() > 128 {
                let removable: Vec<String> = runs
                    .iter()
                    .filter(|(k, r)| {
                        k.as_str() != run_id.as_str()
                            && r.snapshot.read().unwrap().status != "running"
                    })
                    .map(|(k, _)| k.clone())
                    .take(runs.len().saturating_sub(128))
                    .collect();
                for key in removable {
                    runs.remove(&key);
                }
            }
        }

        let exec = Arc::clone(self);
        let rid = run_id.clone();
        tokio::spawn(async move {
            exec.execute_run(rid, spec, record).await;
        });

        Ok((run_id, rx))
    }

    pub fn get_run(&self, run_id: &str) -> Option<PipelineRunSnapshot> {
        self.runs
            .read()
            .unwrap()
            .get(run_id)
            .map(|r| r.snapshot.read().unwrap().clone())
    }

    pub fn subscribe(
        &self,
        run_id: &str,
    ) -> Option<(Vec<PipelineEvent>, broadcast::Receiver<PipelineEvent>)> {
        let rec = self.runs.read().unwrap().get(run_id).cloned()?;
        let history = rec.snapshot.read().unwrap().events.clone();
        let rx = rec.tx.subscribe();
        Some((history, rx))
    }

    fn node_label(&self, node_id_hex: &str) -> String {
        if let Ok(nid) = NodeId::try_from(node_id_hex)
            && let Some(info) = self.swarm.node_info(&nid)
        {
            return info.name;
        }
        node_id_hex.chars().take(8).collect()
    }

    /// Pipeline spans share one trace id derived from the run id, so every
    /// stage of a run lands in the same waterfall.
    fn record_event_span(&self, event: &PipelineEvent) {
        let (name, run_id, stage_id, node_id, ok, attributes, latency_ms) = match event {
            PipelineEvent::StageAssigned {
                run_id,
                stage_id,
                role,
                node_id,
                model,
                iteration,
                ..
            } => (
                crate::trace::SPAN_PIPELINE_STAGE,
                run_id.as_str(),
                stage_id.as_str(),
                node_id.as_str(),
                true,
                serde_json::json!({
                    "role": role,
                    "model": model,
                    "iteration": iteration,
                }),
                0u64,
            ),
            PipelineEvent::LoopRetry {
                run_id,
                to_stage_id,
                iteration,
                max_iterations,
                reason,
                ..
            } => (
                crate::trace::SPAN_CRITIC_LOOP,
                run_id.as_str(),
                to_stage_id.as_str(),
                "",
                true,
                serde_json::json!({
                    "iteration": iteration,
                    "max_iterations": max_iterations,
                    "reason": reason,
                }),
                0u64,
            ),
            PipelineEvent::ToolCallResult {
                run_id,
                stage_id,
                tool,
                target_node_id,
                ok,
                latency_ms,
                ..
            } => (
                crate::trace::SPAN_MCP_EXEC,
                run_id.as_str(),
                stage_id.as_str(),
                target_node_id.as_str(),
                *ok,
                serde_json::json!({ "tool": tool, "pipeline": true }),
                *latency_ms,
            ),
            _ => return,
        };
        let trace_id = pipeline_trace_id(run_id);
        let span_id = pipeline_span_id();
        let ctx = crate::trace::TraceContext {
            trace_id,
            span_id,
            parent_span_id: None,
        };
        let started = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(latency_ms))
            .unwrap_or_else(std::time::Instant::now);
        let traces = std::sync::Arc::new(crate::trace::TraceStore::new(
            self.swarm.store(),
            &crate::config::TraceConfig::default(),
        ));
        let mut attributes = attributes;
        if let Some(object) = attributes.as_object_mut() {
            object.insert("stage_id".into(), serde_json::json!(stage_id));
        }
        crate::trace::record_async(
            traces,
            ctx,
            name,
            started,
            ok,
            attributes,
            (!node_id.is_empty()).then(|| node_id.to_string()),
        );
    }

    fn emit(&self, record: &PipelineRunRecord, event: PipelineEvent) {
        self.record_event_span(&event);
        {
            let mut snap = record.snapshot.write().unwrap();
            let is_token = matches!(event, PipelineEvent::TokenChunk { .. });
            if !is_token || snap.events.len() < 1024 {
                if snap.events.len() >= 2048
                    && let Some(pos) = snap
                        .events
                        .iter()
                        .position(|ev| matches!(ev, PipelineEvent::TokenChunk { .. }))
                {
                    snap.events.remove(pos);
                }
                if snap.events.len() < 2048 {
                    snap.events.push(event.clone());
                }
            }
        }
        let self_id = self.swarm.identity();
        let self_hex = self_id.to_hex();
        let self_name = self
            .swarm
            .node_info(&self_id)
            .map(|n| n.name)
            .unwrap_or_else(|| self_hex[..8.min(self_hex.len())].to_string());
        let tail_ev = match &event {
            PipelineEvent::PipelineStarted {
                run_id,
                name,
                max_iterations,
            } => Some(crate::ide::tail::SwarmTailEvent {
                seq: 0,
                timestamp_ms: 0,
                kind: "pipeline_status".into(),
                source_node: self_name.clone(),
                target_node: self_name.clone(),
                source_node_id: Some(self_hex.clone()),
                target_node_id: Some(self_hex),
                traffic_type: None,
                model: None,
                tool_name: None,
                tool: None,
                stage_id: None,
                run_id: Some(run_id.clone()),
                status: "running".into(),
                exit_code: None,
                latency_ms: None,
                stdout: None,
                stderr: None,
                message: Some(format!(
                    "pipeline '{name}' started (max_iterations={max_iterations})"
                )),
                ..Default::default()
            }),
            PipelineEvent::StageAssigned {
                run_id,
                stage_id,
                role,
                node_id,
                node_name,
                model,
                iteration,
                ..
            } => {
                let prev_node_id = {
                    let mut last = record.last_stage_node.lock().unwrap();
                    let prev = last.clone().unwrap_or_else(|| self_hex.clone());
                    *last = Some(node_id.clone());
                    prev
                };
                record
                    .stage_nodes
                    .lock()
                    .unwrap()
                    .insert(stage_id.clone(), node_id.clone());
                let source_label = self.node_label(&prev_node_id);
                Some(crate::ide::tail::SwarmTailEvent {
                    seq: 0,
                    timestamp_ms: 0,
                    kind: "pipeline_stage".into(),
                    source_node: source_label,
                    target_node: node_name.clone(),
                    source_node_id: Some(prev_node_id),
                    target_node_id: Some(node_id.clone()),
                    traffic_type: Some("pipeline_handoff".into()),
                    model: Some(model.clone()),
                    tool_name: None,
                    tool: None,
                    stage_id: Some(stage_id.clone()),
                    run_id: Some(run_id.clone()),
                    status: "running".into(),
                    exit_code: None,
                    latency_ms: None,
                    stdout: None,
                    stderr: None,
                    message: Some(format!(
                        "stage '{stage_id}' ({role}) #{iteration} -> {model}"
                    )),
                    ..Default::default()
                })
            }
            PipelineEvent::ToolCallDispatched {
                run_id,
                stage_id,
                tool,
                target_node_id,
                ..
            } => {
                let caller_node_id = record
                    .stage_nodes
                    .lock()
                    .unwrap()
                    .get(stage_id)
                    .cloned()
                    .unwrap_or_else(|| self_hex.clone());
                Some(crate::ide::tail::SwarmTailEvent {
                    seq: 0,
                    timestamp_ms: 0,
                    kind: "pipeline_tool".into(),
                    source_node: self.node_label(&caller_node_id),
                    target_node: self.node_label(target_node_id),
                    source_node_id: Some(caller_node_id),
                    target_node_id: Some(target_node_id.clone()),
                    traffic_type: Some("mcp_call".into()),
                    model: None,
                    tool_name: Some(tool.clone()),
                    tool: Some(tool.clone()),
                    stage_id: Some(stage_id.clone()),
                    run_id: Some(run_id.clone()),
                    status: "running".into(),
                    exit_code: None,
                    latency_ms: None,
                    stdout: None,
                    stderr: None,
                    message: Some(format!("stage '{stage_id}' dispatched {tool}")),
                    ..Default::default()
                })
            }
            PipelineEvent::ToolCallApprovalNeeded {
                run_id,
                stage_id,
                approval_id,
                tool,
                target_node_id,
                permission_tier,
                ..
            } => {
                let caller_node_id = record
                    .stage_nodes
                    .lock()
                    .unwrap()
                    .get(stage_id)
                    .cloned()
                    .unwrap_or_else(|| self_hex.clone());
                Some(crate::ide::tail::SwarmTailEvent {
                    seq: 0,
                    timestamp_ms: 0,
                    kind: "pipeline_tool".into(),
                    source_node: self.node_label(&caller_node_id),
                    target_node: self.node_label(target_node_id),
                    source_node_id: Some(caller_node_id),
                    target_node_id: Some(target_node_id.clone()),
                    traffic_type: Some("mcp_call".into()),
                    model: None,
                    tool_name: Some(tool.clone()),
                    tool: Some(tool.clone()),
                    stage_id: Some(stage_id.clone()),
                    run_id: Some(run_id.clone()),
                    status: "approval_required".into(),
                    exit_code: None,
                    latency_ms: None,
                    stdout: None,
                    stderr: None,
                    message: Some(format!("approval {approval_id} needed ({permission_tier})")),
                    ..Default::default()
                })
            }
            PipelineEvent::ToolCallResult {
                run_id,
                stage_id,
                tool,
                target_node_id,
                ok,
                latency_ms,
                output,
                ..
            } => {
                let caller_node_id = record
                    .stage_nodes
                    .lock()
                    .unwrap()
                    .get(stage_id)
                    .cloned()
                    .unwrap_or_else(|| self_hex.clone());
                Some(crate::ide::tail::SwarmTailEvent {
                    seq: 0,
                    timestamp_ms: 0,
                    kind: "pipeline_tool".into(),
                    source_node: self.node_label(target_node_id),
                    target_node: self.node_label(&caller_node_id),
                    source_node_id: Some(target_node_id.clone()),
                    target_node_id: Some(caller_node_id),
                    traffic_type: Some("mcp_result".into()),
                    model: None,
                    tool_name: Some(tool.clone()),
                    tool: Some(tool.clone()),
                    stage_id: Some(stage_id.clone()),
                    run_id: Some(run_id.clone()),
                    status: if *ok { "ok".into() } else { "error".into() },
                    exit_code: Some(if *ok { 0 } else { 1 }),
                    latency_ms: Some(*latency_ms),
                    stdout: ok.then(|| clip_str(output, 2000)),
                    stderr: (!ok).then(|| clip_str(output, 2000)),
                    message: None,
                    ..Default::default()
                })
            }
            PipelineEvent::LoopRetry {
                run_id,
                from_stage_id,
                to_stage_id,
                iteration,
                max_iterations,
                reason,
            } => {
                let (from_node_id, to_node_id) = {
                    let map = record.stage_nodes.lock().unwrap();
                    (
                        map.get(from_stage_id)
                            .cloned()
                            .unwrap_or_else(|| self_hex.clone()),
                        map.get(to_stage_id)
                            .cloned()
                            .unwrap_or_else(|| self_hex.clone()),
                    )
                };
                Some(crate::ide::tail::SwarmTailEvent {
                    seq: 0,
                    timestamp_ms: 0,
                    kind: "pipeline_status".into(),
                    source_node: self.node_label(&from_node_id),
                    target_node: self.node_label(&to_node_id),
                    source_node_id: Some(from_node_id),
                    target_node_id: Some(to_node_id),
                    traffic_type: Some("critique_loop".into()),
                    model: None,
                    tool_name: None,
                    tool: None,
                    stage_id: Some(to_stage_id.clone()),
                    run_id: Some(run_id.clone()),
                    status: "info".into(),
                    exit_code: None,
                    latency_ms: None,
                    stdout: None,
                    stderr: None,
                    message: Some(format!(
                        "{from_stage_id} -> {to_stage_id} Iter {iteration}/{max_iterations}: {reason}"
                    )),
                    ..Default::default()
                })
            }
            PipelineEvent::NodeFailover {
                run_id,
                stage_id,
                failed_node_id,
                new_node_id,
                reason,
            } => {
                let target_hex = new_node_id.clone().unwrap_or_else(|| self_hex.clone());
                Some(crate::ide::tail::SwarmTailEvent {
                    seq: 0,
                    timestamp_ms: 0,
                    kind: "pipeline_status".into(),
                    source_node: self.node_label(failed_node_id),
                    target_node: self.node_label(&target_hex),
                    source_node_id: Some(failed_node_id.clone()),
                    target_node_id: Some(target_hex),
                    traffic_type: Some("failover".into()),
                    model: None,
                    tool_name: None,
                    tool: None,
                    stage_id: Some(stage_id.clone()),
                    run_id: Some(run_id.clone()),
                    status: "error".into(),
                    exit_code: None,
                    latency_ms: None,
                    stdout: None,
                    stderr: Some(reason.clone()),
                    message: Some("node failover".into()),
                    ..Default::default()
                })
            }
            PipelineEvent::PipelineFinished {
                run_id, ok, error, ..
            } => Some(crate::ide::tail::SwarmTailEvent {
                seq: 0,
                timestamp_ms: 0,
                kind: "pipeline_status".into(),
                source_node: self_name.clone(),
                target_node: self_name,
                source_node_id: Some(self_hex.clone()),
                target_node_id: Some(self_hex),
                traffic_type: None,
                model: None,
                tool_name: None,
                tool: None,
                stage_id: None,
                run_id: Some(run_id.clone()),
                status: if *ok { "ok".into() } else { "error".into() },
                exit_code: Some(if *ok { 0 } else { 1 }),
                latency_ms: None,
                stdout: None,
                stderr: error.clone(),
                message: Some(if *ok {
                    "pipeline finished".into()
                } else {
                    "pipeline failed".into()
                }),
                ..Default::default()
            }),
            _ => None,
        };
        if let Some(ev) = tail_ev {
            self.mcp_router.tail_hub().publish(ev);
        }
        let _ = record.tx.send(event);
    }

    async fn execute_run(
        self: &Arc<Self>,
        run_id: String,
        spec: PipelineSpec,
        record: Arc<PipelineRunRecord>,
    ) {
        let preflight = run_preflight(&spec, &self.swarm, &self.mcp_router);
        self.emit(
            &record,
            PipelineEvent::PreflightResult {
                run_id: run_id.clone(),
                ok: preflight.ok,
                checked_nodes: preflight.checked_nodes,
                eligible_nodes: preflight.eligible_nodes,
                missing_capabilities: preflight.missing_capabilities.clone(),
                stage_assignments: preflight.stage_assignments.clone(),
            },
        );
        if !preflight.ok {
            let ctx = record.snapshot.read().unwrap().context.clone();
            let msg = preflight
                .missing_capabilities
                .iter()
                .map(|m| format!("{}: {}", m.stage_id, m.detail))
                .collect::<Vec<_>>()
                .join("; ");
            {
                let mut snap = record.snapshot.write().unwrap();
                snap.status = "preflight_failed".into();
            }
            self.emit(
                &record,
                PipelineEvent::PipelineFinished {
                    run_id,
                    ok: false,
                    loop_limit_reached: false,
                    final_artifact: None,
                    error: Some(format!("pre-flight capability gate failed: {msg}")),
                    context: Box::new(ctx),
                },
            );
            return;
        }

        self.emit(
            &record,
            PipelineEvent::PipelineStarted {
                run_id: run_id.clone(),
                name: spec.name.clone(),
                max_iterations: spec.max_iterations,
            },
        );

        let mut ctx = record.snapshot.read().unwrap().context.clone();
        let mut last_artifact: Option<StageArtifact> = None;
        let mut idx: usize = 0;
        let max_total_steps = spec
            .stages
            .len()
            .saturating_mul(spec.max_iterations.max(1) as usize)
            .saturating_add(spec.max_iterations.max(1) as usize)
            .max(16);
        let mut total_steps: usize = 0;

        while idx < spec.stages.len() {
            if total_steps >= max_total_steps {
                ctx.loop_limit_reached = true;
                break;
            }
            total_steps += 1;
            match &spec.stages[idx] {
                PipelineStep::Stage(stage) => {
                    let iter = ctx.iterations.get(&stage.stage_id).copied().unwrap_or(0) + 1;
                    ctx.iterations.insert(stage.stage_id.clone(), iter);

                    match self
                        .run_single_stage(&run_id, &spec, stage, iter, &mut ctx, &record)
                        .await
                    {
                        Ok(artifact) => {
                            ctx.summaries.push(format!(
                                "[{} #{} on {}] {}",
                                stage.stage_id, iter, artifact.node_name, artifact.summary
                            ));
                            ctx.artifacts
                                .insert(stage.stage_id.clone(), artifact.clone());
                            last_artifact = Some(artifact.clone());

                            if let Some(ref loop_target) = stage.loop_back_to
                                && needs_revision(&artifact.output)
                            {
                                let cap =
                                    stage.max_iterations.unwrap_or(spec.max_iterations).max(1);
                                if iter < cap {
                                    let fb = extract_feedback(&artifact.output);
                                    ctx.critique_feedback = Some(fb.clone());
                                    self.emit(
                                        &record,
                                        PipelineEvent::LoopRetry {
                                            run_id: run_id.clone(),
                                            from_stage_id: stage.stage_id.clone(),
                                            to_stage_id: loop_target.clone(),
                                            iteration: iter,
                                            max_iterations: cap,
                                            reason: fb,
                                        },
                                    );
                                    if let Some(target_idx) = spec.stages.iter().position(|step| {
                                        matches!(step, PipelineStep::Stage(s) if s.stage_id == *loop_target)
                                    }) {
                                        idx = target_idx;
                                        continue;
                                    }
                                } else {
                                    ctx.loop_limit_reached = true;
                                }
                            }
                        }
                        Err(err) => {
                            let mut snap = record.snapshot.write().unwrap();
                            snap.status = "failed".into();
                            snap.context = ctx.clone();
                            drop(snap);
                            self.emit(
                                &record,
                                PipelineEvent::PipelineFinished {
                                    run_id,
                                    ok: false,
                                    loop_limit_reached: ctx.loop_limit_reached,
                                    final_artifact: last_artifact.map(Box::new),
                                    error: Some(err),
                                    context: Box::new(ctx),
                                },
                            );
                            return;
                        }
                    }
                }
                PipelineStep::Parallel(group) => {
                    let mut join_set = JoinSet::new();
                    let spec_arc = Arc::new(spec.clone());
                    for stage in &group.parallel {
                        let exec = Arc::clone(self);
                        let spec_ref = Arc::clone(&spec_arc);
                        let stage_owned = stage.clone();
                        let mut local_ctx = ctx.clone();
                        let rid = run_id.clone();
                        let rec = Arc::clone(&record);
                        let branch_timeout =
                            Duration::from_millis(stage.timeout_ms.max(100).saturating_add(5_000));
                        join_set.spawn(async move {
                            let sid = stage_owned.stage_id.clone();
                            let res = match tokio::time::timeout(
                                branch_timeout,
                                exec.run_single_stage(
                                    &rid,
                                    &spec_ref,
                                    &stage_owned,
                                    1,
                                    &mut local_ctx,
                                    &rec,
                                ),
                            )
                            .await
                            {
                                Ok(r) => r,
                                Err(_) => Err(format!(
                                    "parallel branch '{}' timed out after {}ms",
                                    sid,
                                    branch_timeout.as_millis()
                                )),
                            };
                            (sid, res, local_ctx.tool_outputs)
                        });
                    }
                    let mut any_ok = false;
                    while let Some(joined) = join_set.join_next().await {
                        match joined {
                            Ok((sid, res, tools)) => {
                                ctx.tool_outputs.extend(tools);
                                match res {
                                    Ok(art) => {
                                        any_ok = true;
                                        ctx.summaries.push(format!(
                                            "[{}::{} on {}] {}",
                                            group.group_id, sid, art.node_name, art.summary
                                        ));
                                        ctx.artifacts.insert(sid, art.clone());
                                        last_artifact = Some(art);
                                    }
                                    Err(err) => {
                                        ctx.summaries.push(format!(
                                            "[{}::{} failed] {}",
                                            group.group_id, sid, err
                                        ));
                                    }
                                }
                            }
                            Err(join_err) => {
                                ctx.summaries.push(format!(
                                    "[{} branch panicked] {}",
                                    group.group_id, join_err
                                ));
                            }
                        }
                    }
                    if !any_ok && !group.parallel.is_empty() {
                        let mut snap = record.snapshot.write().unwrap();
                        snap.status = "failed".into();
                        snap.context = ctx.clone();
                        drop(snap);
                        self.emit(
                            &record,
                            PipelineEvent::PipelineFinished {
                                run_id,
                                ok: false,
                                loop_limit_reached: ctx.loop_limit_reached,
                                final_artifact: last_artifact.map(Box::new),
                                error: Some(format!(
                                    "all branches in parallel group '{}' failed",
                                    group.group_id
                                )),
                                context: Box::new(ctx),
                            },
                        );
                        return;
                    }
                }
            }
            idx += 1;
        }

        {
            let mut snap = record.snapshot.write().unwrap();
            snap.status = "completed".into();
            snap.loop_limit_reached = ctx.loop_limit_reached;
            snap.context = ctx.clone();
        }
        self.emit(
            &record,
            PipelineEvent::PipelineFinished {
                run_id,
                ok: true,
                loop_limit_reached: ctx.loop_limit_reached,
                final_artifact: last_artifact.map(Box::new),
                error: None,
                context: Box::new(ctx),
            },
        );
    }

    fn resolve_stage_model(&self, stage: &StageSpec) -> Result<String, String> {
        if let Some(ref m) = stage.preferred_model
            && !m.trim().is_empty()
        {
            return Ok(m.trim().to_string());
        }
        let reg = self.swarm.registry();
        let guard = reg.read().unwrap();
        if !stage.role.trim().is_empty()
            && let Some(m) = guard.candidates_for_role(&stage.role).first()
        {
            return Ok(m.id.clone());
        }
        if let Some(m) = guard
            .all()
            .iter()
            .find(|m| m.load_state == LoadState::Loaded)
        {
            return Ok(m.id.clone());
        }
        if let Some(m) = guard.all().first() {
            return Ok(m.id.clone());
        }
        Err(format!("no model available for stage '{}'", stage.stage_id))
    }

    async fn run_single_stage(
        &self,
        run_id: &str,
        spec: &PipelineSpec,
        stage: &StageSpec,
        iteration: u32,
        ctx: &mut PipelineContext,
        record: &PipelineRunRecord,
    ) -> Result<StageArtifact, String> {
        let model = self.resolve_stage_model(stage)?;
        let affinity_key = format!("pipeline:{}:stage:{}", run_id, stage.stage_id);
        let mut excluded: Vec<NodeId> = Vec::new();

        for attempt in 0..3 {
            let opts = RouteOptions {
                affinity_key: Some(affinity_key.clone()),
                required_role: (!stage.role.trim().is_empty()).then(|| stage.role.clone()),
                required_os: stage.required_os.clone(),
                exclude_nodes: excluded.clone(),
                ..Default::default()
            };
            let (target, req_guard) = self
                .router
                .route_and_reserve(&model, opts)
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| {
                    format!(
                        "no eligible node for stage '{}' model '{}'",
                        stage.stage_id, model
                    )
                })?;

            let node_name = self
                .swarm
                .node_info(&target.node_id)
                .map(|n| n.name)
                .unwrap_or_else(|| target.node_id.short());

            self.emit(
                record,
                PipelineEvent::StageAssigned {
                    run_id: run_id.to_string(),
                    stage_id: stage.stage_id.clone(),
                    role: stage.role.clone(),
                    node_id: target.node_id.to_hex(),
                    node_name: node_name.clone(),
                    model: model.clone(),
                    affinity_hit: target.affinity_hit,
                    iteration,
                },
            );

            let user_prompt = ctx.render_template(&stage.input_template);
            let mut messages = Vec::new();
            if !stage.system_prompt.trim().is_empty() {
                messages.push(json!({ "role": "system", "content": stage.system_prompt }));
            }
            messages.push(json!({ "role": "user", "content": user_prompt }));

            let started = Instant::now();
            let comp_res = {
                let _req_guard = req_guard;

                let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel();
                let rec_ref = record;
                let rid = run_id.to_string();
                let sid = stage.stage_id.clone();

                let timeout = Duration::from_millis(stage.timeout_ms.max(100));
                let comp_fut = self.completer.complete_stage(
                    &target,
                    &model,
                    &messages,
                    stage.max_tokens,
                    timeout,
                    chunk_tx,
                );
                tokio::pin!(comp_fut);

                loop {
                    tokio::select! {
                        maybe_chunk = chunk_rx.recv() => {
                            if let Some(delta) = maybe_chunk {
                                self.emit(rec_ref, PipelineEvent::TokenChunk {
                                    run_id: rid.clone(),
                                    stage_id: sid.clone(),
                                    delta,
                                });
                            }
                        }
                        res = &mut comp_fut => {
                            while let Ok(delta) = chunk_rx.try_recv() {
                                self.emit(rec_ref, PipelineEvent::TokenChunk {
                                    run_id: rid.clone(),
                                    stage_id: sid.clone(),
                                    delta,
                                });
                            }
                            break res;
                        }
                    }
                }
            };

            let timeout = Duration::from_millis(stage.timeout_ms.max(100));

            match comp_res {
                Ok(mut out) => {
                    self.swarm.record_recovery(target.node_id);

                    // Handle optional tool calls (structured or JSON directive) using SAME sticky affinity!
                    let mut calls = out.tool_calls.clone();
                    if calls.is_empty()
                        && let Some((t_name, t_args)) = parse_inline_tool_directive(&out.text)
                    {
                        calls.push((t_name, t_args));
                    }

                    if !calls.is_empty() {
                        for (tool_ref, args) in calls {
                            let resolved = self.mcp_router.resolve_target(
                                &tool_ref,
                                stage.required_os.as_deref(),
                                None,
                            );
                            let (target_node, resolved_tool, tier) = match resolved {
                                Ok(r) => r,
                                Err(err) => {
                                    self.emit(
                                        record,
                                        PipelineEvent::ToolCallResult {
                                            run_id: run_id.to_string(),
                                            stage_id: stage.stage_id.clone(),
                                            tool: tool_ref.clone(),
                                            target_node_id: String::new(),
                                            ok: false,
                                            latency_ms: 0,
                                            output: err,
                                            truncated: false,
                                        },
                                    );
                                    continue;
                                }
                            };
                            self.emit(
                                record,
                                PipelineEvent::ToolCallDispatched {
                                    run_id: run_id.to_string(),
                                    stage_id: stage.stage_id.clone(),
                                    tool: resolved_tool.clone(),
                                    target_node_id: target_node.to_hex(),
                                    permission_tier: tier,
                                    args: args.clone(),
                                },
                            );

                            let must_prompt = tier == PermissionTier::Restricted
                                || (tier.requires_approval() && spec.require_approval_for_mutating);
                            let (approved, approval_id) = if must_prompt {
                                let (aid, rx) = self.mcp_router.approvals.request_approval(
                                    resolved_tool.clone(),
                                    target_node.to_hex(),
                                    tier,
                                    args.clone(),
                                );
                                self.emit(
                                    record,
                                    PipelineEvent::ToolCallApprovalNeeded {
                                        run_id: run_id.to_string(),
                                        stage_id: stage.stage_id.clone(),
                                        approval_id: aid.clone(),
                                        tool: resolved_tool.clone(),
                                        target_node_id: target_node.to_hex(),
                                        permission_tier: tier,
                                        args: args.clone(),
                                    },
                                );
                                let ok = tokio::time::timeout(Duration::from_secs(120), rx)
                                    .await
                                    .ok()
                                    .and_then(|r| r.ok())
                                    .unwrap_or(false);
                                (ok, ok.then_some(aid))
                            } else if tier.requires_approval() {
                                let grant = self.mcp_router.approvals.issue_internal_grant(
                                    resolved_tool.clone(),
                                    target_node.to_hex(),
                                    &args,
                                );
                                (true, Some(grant))
                            } else {
                                (true, None)
                            };

                            let tool_res = if approved {
                                self.mcp_router
                                    .dispatch(
                                        &format!("{}::{}", target_node.to_hex(), resolved_tool),
                                        args,
                                        stage.required_os.as_deref(),
                                        None,
                                        approval_id,
                                        Some(stage.timeout_ms),
                                    )
                                    .await
                            } else {
                                crate::mcp::distributed::McpExecuteResult {
                                    ok: false,
                                    status: "denied".into(),
                                    exit_code: 403,
                                    output: "tool execution denied by operator".into(),
                                    truncated: false,
                                    latency_ms: 0,
                                    node_id: target_node.to_hex(),
                                    tool: resolved_tool.clone(),
                                    permission_tier: tier,
                                    approval_id: None,
                                }
                            };

                            self.emit(
                                record,
                                PipelineEvent::ToolCallResult {
                                    run_id: run_id.to_string(),
                                    stage_id: stage.stage_id.clone(),
                                    tool: tool_res.tool.clone(),
                                    target_node_id: tool_res.node_id.clone(),
                                    ok: tool_res.ok,
                                    latency_ms: tool_res.latency_ms,
                                    output: tool_res.output.clone(),
                                    truncated: tool_res.truncated,
                                },
                            );

                            ctx.tool_outputs.push(ToolTraceEntry {
                                stage_id: stage.stage_id.clone(),
                                tool: tool_res.tool.clone(),
                                target_node_id: tool_res.node_id.clone(),
                                permission_tier: tier,
                                approved,
                                ok: tool_res.ok,
                                latency_ms: tool_res.latency_ms,
                                output: tool_res.output.clone(),
                            });

                            // Follow-up turn pinned to the same node via Sticky KV-Cache Affinity
                            // (breaking affinity only if the node became draining/degraded).
                            let follow_target = if self.swarm.execution_ready(&target.node_id) {
                                None
                            } else {
                                self.router
                                    .route_with_options(
                                        &model,
                                        RouteOptions {
                                            affinity_key: Some(affinity_key.clone()),
                                            required_role: (!stage.role.trim().is_empty())
                                                .then(|| stage.role.clone()),
                                            required_os: stage.required_os.clone(),
                                            ..Default::default()
                                        },
                                    )
                                    .await
                                    .ok()
                                    .flatten()
                            };
                            let active_follow_target = follow_target.as_ref().unwrap_or(&target);

                            let followup_msgs = vec![
                                json!({ "role": "system", "content": stage.system_prompt }),
                                json!({ "role": "user", "content": user_prompt }),
                                json!({ "role": "assistant", "content": out.text }),
                                json!({ "role": "user", "content": format!("Tool `{}` result (ok={}):\n{}", tool_res.tool, tool_res.ok, tool_res.output) }),
                            ];
                            let _follow_guard = self
                                .swarm
                                .vram_broker()
                                .acquire_request_guard(active_follow_target.node_id, model.clone());
                            let (ftx, mut frx) = mpsc::unbounded_channel();
                            let follow_fut = self.completer.complete_stage(
                                active_follow_target,
                                &model,
                                &followup_msgs,
                                stage.max_tokens,
                                timeout,
                                ftx,
                            );
                            tokio::pin!(follow_fut);
                            let follow_res = loop {
                                tokio::select! {
                                    maybe_delta = frx.recv() => {
                                        if let Some(delta) = maybe_delta {
                                            self.emit(
                                                record,
                                                PipelineEvent::TokenChunk {
                                                    run_id: run_id.to_string(),
                                                    stage_id: stage.stage_id.clone(),
                                                    delta,
                                                },
                                            );
                                        }
                                    }
                                    res = &mut follow_fut => {
                                        while let Ok(delta) = frx.try_recv() {
                                            self.emit(
                                                record,
                                                PipelineEvent::TokenChunk {
                                                    run_id: run_id.to_string(),
                                                    stage_id: stage.stage_id.clone(),
                                                    delta,
                                                },
                                            );
                                        }
                                        break res;
                                    }
                                }
                            };
                            if let Ok(follow) = follow_res {
                                out.text = follow.text;
                            }
                        }
                    }

                    let summary = clip_str(out.text.trim(), 600);
                    return Ok(StageArtifact {
                        stage_id: stage.stage_id.clone(),
                        role: stage.role.clone(),
                        node_id: target.node_id.to_hex(),
                        node_name,
                        model: model.clone(),
                        iteration,
                        affinity_hit: target.affinity_hit,
                        status: if needs_revision(&out.text) {
                            "revise".into()
                        } else {
                            "ok".into()
                        },
                        summary,
                        output: out.text,
                        latency_ms: started.elapsed().as_millis() as u64,
                    });
                }
                Err(err) => {
                    self.swarm.record_failure(target.node_id);
                    excluded.push(target.node_id);
                    self.emit(
                        record,
                        PipelineEvent::NodeFailover {
                            run_id: run_id.to_string(),
                            stage_id: stage.stage_id.clone(),
                            failed_node_id: target.node_id.to_hex(),
                            new_node_id: None,
                            reason: err.clone(),
                        },
                    );
                    if attempt == 2 {
                        return Err(format!(
                            "stage '{}' failed after failover attempts: {err}",
                            stage.stage_id
                        ));
                    }
                }
            }
        }
        Err(format!(
            "stage '{}' exhausted failover attempts",
            stage.stage_id
        ))
    }
}

fn needs_revision(output: &str) -> bool {
    let trimmed = output.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && let Some(status) = val.get("status").and_then(|s| s.as_str())
    {
        return status.eq_ignore_ascii_case("revise");
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("\"status\": \"revise\"")
        || lower.contains("\"status\":\"revise\"")
        || lower.contains("status: revise")
}

fn extract_feedback(output: &str) -> String {
    let trimmed = output.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && let Some(fb) = val.get("feedback").and_then(|s| s.as_str())
    {
        return fb.to_string();
    }
    clip_str(trimmed, 800)
}

fn parse_inline_tool_directive(text: &str) -> Option<(String, Value)> {
    let trimmed = text.trim();
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let tool = val.get("tool").and_then(|v| v.as_str())?;
    let args = val.get("args").cloned().unwrap_or_else(|| json!({}));
    Some((tool.to_string(), args))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::control::{SchedulingEngine, VramBroker};
    use crate::hardware::traits::{GpuInfo, GpuVendor, HardwareSnapshot};
    use crate::identity::NodeIdentity;
    use crate::mcp::distributed::AdvertisedMcpTool;
    use crate::registry::{ModelEntry, ModelRegistry};
    use crate::store::Store;
    use crate::tools::ToolService;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockCompleter {
        always_revise: bool,
        calls: Arc<AtomicUsize>,
        seen_nodes: Arc<std::sync::Mutex<Vec<(String, NodeId, bool)>>>,
    }

    #[async_trait]
    impl StageCompleter for MockCompleter {
        async fn complete_stage(
            &self,
            target: &RouteTarget,
            _model: &str,
            messages: &[Value],
            _max_tokens: u64,
            _timeout: Duration,
            on_chunk: mpsc::UnboundedSender<String>,
        ) -> Result<StageCompletionOutput, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let sys = messages
                .first()
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_str())
                .unwrap_or("");
            let stage = if sys.starts_with("You are the Architect") {
                "architect"
            } else if sys.starts_with("You are the Coder") {
                "coder"
            } else {
                "critic"
            };
            self.seen_nodes.lock().unwrap().push((
                stage.into(),
                target.node_id,
                target.affinity_hit,
            ));

            let reply = if stage == "critic" && self.always_revise {
                r#"{"status":"revise","feedback":"fix edge case"}"#.to_string()
            } else {
                format!("{stage}-done")
            };
            let _ = on_chunk.send(reply.clone());
            Ok(StageCompletionOutput {
                text: reply,
                tool_calls: Vec::new(),
            })
        }
    }

    async fn setup_test_swarm(
        vram_free_mb: u64,
    ) -> (Arc<SwarmControl>, Arc<Router>, Arc<SwarmToolRouter>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("pipe.db")).unwrap());
        let ident = NodeIdentity::generate("node-a".into()).unwrap();
        let mut cfg = Config::default();
        cfg.tools.workspace = Some(dir.path().join("ws").display().to_string());
        cfg.tools.mcp.clear();
        std::mem::forget(dir);

        let scheduler = Arc::new(SchedulingEngine::new());
        let vram = Arc::new(VramBroker::new(cfg.vram.clone()));
        let registry = Arc::new(RwLock::new(ModelRegistry::new()));
        let swarm = Arc::new(SwarmControl::new(
            cfg.clone(),
            ident.id(),
            Arc::clone(&scheduler),
            vram,
            store,
            registry,
        ));
        swarm.register_self("node-a".into(), "linux".into(), "x86_64".into(), 8080);

        let total_bytes = 8192 * 1024 * 1024u64;
        let used_bytes = total_bytes.saturating_sub(vram_free_mb * 1024 * 1024);
        swarm.update_hardware(
            ident.id(),
            HardwareSnapshot {
                gpus: vec![GpuInfo {
                    index: 0,
                    vendor: GpuVendor::Nvidia,
                    name: Some("RTX".into()),
                    vram_total_bytes: Some(total_bytes),
                    vram_used_bytes: Some(used_bytes),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let mut entry = ModelEntry::new("qwen-coder".into(), "Qwen Coder".into());
        entry.host_node = Some(ident.id());
        entry.load_state = LoadState::Loaded;
        swarm.registry().write().unwrap().upsert(entry);
        swarm.registry().write().unwrap().set_load_state(
            "qwen-coder",
            ident.id(),
            LoadState::Loaded,
        );

        let router = Arc::new(Router::new(Arc::clone(&swarm), scheduler));
        let tools =
            Arc::new(ToolService::bootstrap(&cfg.tools, std::path::Path::new("/tmp")).await);
        let nc = Arc::new(NodeClient::new(
            ident.signing_key().unwrap(),
            ident.id(),
            ident.public_key_hex(),
            Duration::from_secs(5),
        ));
        let mcp_router = Arc::new(SwarmToolRouter::new(Arc::clone(&swarm), tools, nc));
        (swarm, router, mcp_router)
    }

    #[tokio::test]
    async fn preflight_capability_gate_rejects_missing_tools_draining_nodes_and_low_vram() {
        let (swarm, router, mcp_router) = setup_test_swarm(4096).await;
        let mut spec = crate::pipeline::architect_coder_critic_preset();
        spec.stages[0] = PipelineStep::Stage(StageSpec {
            stage_id: "architect".into(),
            role: "architect".into(),
            preferred_model: Some("qwen-coder".into()),
            required_mcp_tools: vec!["nonexistent_tool".into()],
            required_os: None,
            system_prompt: String::new(),
            input_template: String::new(),
            timeout_ms: 5000,
            max_tokens: 256,
            loop_back_to: None,
            max_iterations: None,
        });
        let report = run_preflight(&spec, &swarm, &mcp_router);
        assert!(!report.ok);
        assert!(
            report
                .missing_capabilities
                .iter()
                .any(|m| m.kind == "missing_mcp_tool")
        );

        // Fix tool requirement -> passes when node is online and above VRAM floor
        if let PipelineStep::Stage(ref mut s) = spec.stages[0] {
            s.required_mcp_tools = vec!["read_file".into()];
        }
        let ok_report = run_preflight(&spec, &swarm, &mcp_router);
        assert!(ok_report.ok, "{:?}", ok_report.missing_capabilities);

        // Draining node causes preflight failure before Stage 1
        swarm.set_draining(swarm.identity(), true);
        let drain_report = run_preflight(&spec, &swarm, &mcp_router);
        assert!(!drain_report.ok);
        assert!(
            drain_report
                .missing_capabilities
                .iter()
                .any(|m| m.kind == "no_eligible_nodes")
        );

        // Un-drain, but drop free VRAM below 1536 MB floor on a cold model
        swarm.set_draining(swarm.identity(), false);
        let (_swarm2, _router2, mcp2) = setup_test_swarm(512).await;
        let mut entry2 = ModelEntry::new("cold-model".into(), "Cold".into());
        entry2.host_node = Some(_swarm2.identity());
        _swarm2.registry().write().unwrap().upsert(entry2);
        if let PipelineStep::Stage(ref mut s) = spec.stages[0] {
            s.preferred_model = Some("cold-model".into());
            s.required_mcp_tools.clear();
        }
        let vram_report = run_preflight(&spec, &_swarm2, &mcp2);
        assert!(!vram_report.ok);
        assert!(
            vram_report
                .missing_capabilities
                .iter()
                .any(|m| m.kind == "vram_floor")
        );
        let _ = router;
        let _ = mcp_router;
        let _ = AdvertisedMcpTool {
            name: String::new(),
            server: String::new(),
            description: String::new(),
            input_schema: Value::Null,
            permission_tier: crate::mcp::distributed::PermissionTier::ReadOnly,
            node_id: String::new(),
            node_name: String::new(),
            os: String::new(),
            roles: vec![],
            upstream: None,
        };
    }

    #[tokio::test]
    async fn worker_mode_refuses_new_pipeline_runs() {
        let (swarm, router, mcp_router) = setup_test_swarm(4096).await;
        let completer = Arc::new(MockCompleter {
            always_revise: false,
            calls: Arc::new(AtomicUsize::new(0)),
            seen_nodes: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let exec = Arc::new(PipelineExecutor::with_completer(
            Arc::clone(&swarm),
            router,
            mcp_router,
            completer,
        ));
        swarm.set_role(crate::control::role::NodeMode::Worker);
        let error = exec
            .start_run(crate::pipeline::architect_coder_critic_preset(), "x".into())
            .unwrap_err();
        assert!(error.contains("worker mode"), "{error}");
        assert_eq!(exec.active_runs(), 0);
    }

    #[tokio::test]
    async fn draining_coordinator_refuses_new_pipeline_runs() {
        let (swarm, router, mcp_router) = setup_test_swarm(4096).await;
        let completer = Arc::new(MockCompleter {
            always_revise: false,
            calls: Arc::new(AtomicUsize::new(0)),
            seen_nodes: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let exec = Arc::new(PipelineExecutor::with_completer(
            Arc::clone(&swarm),
            router,
            mcp_router,
            completer,
        ));
        assert!(swarm.is_coordinator());
        swarm.set_draining(swarm.identity(), true);
        let error = exec
            .start_run(crate::pipeline::architect_coder_critic_preset(), "x".into())
            .unwrap_err();
        assert!(error.contains("draining"), "{error}");
        assert_eq!(exec.active_runs(), 0);
    }

    #[tokio::test]
    async fn bounded_critique_loop_stops_at_max_iterations_with_sticky_affinity() {
        let (swarm, router, mcp_router) = setup_test_swarm(4096).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let seen_nodes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let completer = Arc::new(MockCompleter {
            always_revise: true,
            calls: Arc::clone(&calls),
            seen_nodes: Arc::clone(&seen_nodes),
        });
        let exec = Arc::new(PipelineExecutor::with_completer(
            Arc::clone(&swarm),
            router,
            mcp_router,
            completer,
        ));
        let spec = crate::pipeline::architect_coder_critic_preset();
        let (run_id, mut rx) = exec.start_run(spec, "Build a cache".into()).expect("pipeline starts on a coordinator");

        let mut finished = None;
        let mut loop_retries = 0;
        while let Ok(ev) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            match ev {
                Ok(PipelineEvent::LoopRetry { .. }) => loop_retries += 1,
                Ok(PipelineEvent::PipelineFinished {
                    ok,
                    loop_limit_reached,
                    final_artifact,
                    ..
                }) => {
                    finished = Some((ok, loop_limit_reached, final_artifact));
                    break;
                }
                Err(_) => break,
                _ => {}
            }
        }
        let (ok, loop_limit_reached, final_artifact) = finished.expect("pipeline finished");
        assert!(ok);
        assert!(loop_limit_reached, "should hit max_iterations = 3");
        assert_eq!(
            loop_retries, 2,
            "iter 1 -> retry, iter 2 -> retry, iter 3 -> cap exit"
        );
        assert!(final_artifact.is_some());
        // 1 architect + 3 coder + 3 critic = 7 calls
        assert_eq!(calls.load(Ordering::SeqCst), 7);
        // Verify Sticky KV-Cache Affinity hit on coder & critic retry turns
        let seen = seen_nodes.lock().unwrap();
        let coder_hits: Vec<bool> = seen
            .iter()
            .filter(|(s, _, _)| s == "coder")
            .map(|(_, _, hit)| *hit)
            .collect();
        assert_eq!(coder_hits, vec![false, true, true]);
        assert!(exec.get_run(&run_id).unwrap().loop_limit_reached);
    }

    #[tokio::test]
    async fn parallel_fanout_isolates_single_branch_error_and_completes() {
        struct BranchFailCompleter;
        #[async_trait]
        impl StageCompleter for BranchFailCompleter {
            async fn complete_stage(
                &self,
                _target: &RouteTarget,
                _model: &str,
                messages: &[Value],
                _max_tokens: u64,
                _timeout: Duration,
                on_chunk: mpsc::UnboundedSender<String>,
            ) -> Result<StageCompletionOutput, String> {
                let sys = messages
                    .first()
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_str())
                    .unwrap_or("");
                if sys.contains("FAIL_BRANCH") {
                    Err("branch node offline".into())
                } else {
                    let _ = on_chunk.send("branch-ok".into());
                    Ok(StageCompletionOutput {
                        text: "branch-ok".into(),
                        tool_calls: Vec::new(),
                    })
                }
            }
        }

        let (swarm, router, mcp_router) = setup_test_swarm(4096).await;
        let exec = Arc::new(PipelineExecutor::with_completer(
            Arc::clone(&swarm),
            router,
            mcp_router,
            Arc::new(BranchFailCompleter),
        ));
        let spec = PipelineSpec {
            name: "parallel-isolation".into(),
            max_iterations: 3,
            require_approval_for_mutating: true,
            strict_roles: false,
            stages: vec![PipelineStep::Parallel(
                crate::pipeline::schema::ParallelGroup {
                    group_id: "fanout".into(),
                    parallel: vec![
                        StageSpec {
                            stage_id: "ok-branch".into(),
                            role: String::new(),
                            preferred_model: Some("qwen-coder".into()),
                            required_mcp_tools: vec![],
                            required_os: None,
                            system_prompt: "OK_BRANCH".into(),
                            input_template: "{{goal}}".into(),
                            timeout_ms: 5000,
                            max_tokens: 128,
                            loop_back_to: None,
                            max_iterations: None,
                        },
                        StageSpec {
                            stage_id: "bad-branch".into(),
                            role: String::new(),
                            preferred_model: Some("qwen-coder".into()),
                            required_mcp_tools: vec![],
                            required_os: None,
                            system_prompt: "FAIL_BRANCH".into(),
                            input_template: "{{goal}}".into(),
                            timeout_ms: 5000,
                            max_tokens: 128,
                            loop_back_to: None,
                            max_iterations: None,
                        },
                    ],
                },
            )],
        };

        let (_run_id, mut rx) = exec.start_run(spec, "test fanout".into()).expect("pipeline starts on a coordinator");
        let mut finished = None;
        while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            if let PipelineEvent::PipelineFinished {
                ok,
                final_artifact,
                context,
                ..
            } = ev
            {
                finished = Some((ok, final_artifact, context));
                break;
            }
        }
        let (ok, final_artifact, context) = finished.expect("parallel pipeline should finish");
        assert!(ok);
        assert_eq!(final_artifact.unwrap().output, "branch-ok");
        assert!(
            context
                .summaries
                .iter()
                .any(|s| s.contains("bad-branch failed"))
        );
    }

    #[tokio::test]
    async fn gateway_stage_completer_streams_incremental_sse_chunks() {
        use axum::{Router as AxumRouter, routing::post};
        use tokio::net::TcpListener;

        async fn sse_handler() -> axum::response::Response {
            let chunks = vec![
                Ok::<_, std::io::Error>(axum::body::Bytes::from(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"}}]}\n\n",
                )),
                Ok::<_, std::io::Error>(axum::body::Bytes::from(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"World\"}}]}\n\n",
                )),
                Ok::<_, std::io::Error>(axum::body::Bytes::from("data: [DONE]\n\n")),
            ];
            let stream = futures_util::stream::iter(chunks);
            axum::response::Response::builder()
                .status(axum::http::StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
                .body(axum::body::Body::from_stream(stream))
                .unwrap()
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = AxumRouter::new().route("/v1/chat/completions", post(sse_handler));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let (swarm, _, _) = setup_test_swarm(4096).await;
        let proxy = Arc::new(ProxyClient::new(Duration::from_secs(5)));
        let nc = Arc::new(NodeClient::new(
            NodeIdentity::generate("tmp".into())
                .unwrap()
                .signing_key()
                .unwrap(),
            swarm.identity(),
            String::new(),
            Duration::from_secs(5),
        ));
        let completer = GatewayStageCompleter {
            swarm: Arc::clone(&swarm),
            proxy,
            node_client: nc,
        };
        let target = RouteTarget {
            node_id: swarm.identity(),
            inference_addr: format!("http://{addr}"),
            api_addr: addr,
            backup_inference_addrs: vec![],
            backup_api_addrs: vec![],
            selected_endpoint: Some(addr),
            model: "qwen-coder".into(),
            mode: crate::data::routing::RoutingMode::ModelAffinity,
            score: 1.0,
            reason: "test".into(),
            via_gateway: false,
            affinity_hit: false,
            warm: true,
            link_penalty: None,
            prefix_cache_hit: false,
        };

        let (tx, mut rx) = mpsc::unbounded_channel();
        let out = completer
            .complete_stage(
                &target,
                "qwen-coder",
                &[json!({"role": "user", "content": "hi"})],
                64,
                Duration::from_secs(5),
                tx,
            )
            .await
            .unwrap();
        assert_eq!(out.text, "Hello World");
        let mut received = Vec::new();
        while let Ok(chunk) = rx.try_recv() {
            received.push(chunk);
        }
        assert_eq!(received, vec!["Hello ".to_string(), "World".to_string()]);
    }

    #[tokio::test]
    async fn cyclic_loop_spec_hits_hard_ceiling_without_infinite_recursion() {
        let (swarm, router, mcp_router) = setup_test_swarm(4096).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let seen_nodes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let completer = Arc::new(MockCompleter {
            always_revise: true,
            calls: Arc::clone(&calls),
            seen_nodes,
        });
        let exec = Arc::new(PipelineExecutor::with_completer(
            Arc::clone(&swarm),
            router,
            mcp_router,
            completer,
        ));
        // Cyclic loop pointing back to self with max_iterations = 2 on a second cycle stage.
        let spec = PipelineSpec {
            name: "cyclic-test".into(),
            max_iterations: 2,
            require_approval_for_mutating: true,
            strict_roles: false,
            stages: vec![
                PipelineStep::Stage(StageSpec {
                    stage_id: "coder".into(),
                    role: String::new(),
                    preferred_model: Some("qwen-coder".into()),
                    required_mcp_tools: vec![],
                    required_os: None,
                    system_prompt: "You are the Coder".into(),
                    input_template: "{{goal}}".into(),
                    timeout_ms: 5000,
                    max_tokens: 128,
                    loop_back_to: None,
                    max_iterations: None,
                }),
                PipelineStep::Stage(StageSpec {
                    stage_id: "critic".into(),
                    role: String::new(),
                    preferred_model: Some("qwen-coder".into()),
                    required_mcp_tools: vec![],
                    required_os: None,
                    system_prompt: "You are the Critic".into(),
                    input_template: "{{goal}}".into(),
                    timeout_ms: 5000,
                    max_tokens: 128,
                    loop_back_to: Some("coder".into()),
                    max_iterations: Some(2),
                }),
            ],
        };
        let (_run_id, mut rx) = exec.start_run(spec, "test cap".into()).expect("pipeline starts on a coordinator");
        let mut finished = None;
        while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            if let PipelineEvent::PipelineFinished {
                ok,
                loop_limit_reached,
                ..
            } = ev
            {
                finished = Some((ok, loop_limit_reached));
                break;
            }
        }
        let (ok, loop_limit_reached) = finished.expect("pipeline should terminate cleanly");
        assert!(ok);
        assert!(loop_limit_reached);
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn preflight_rejects_zero_max_iterations_and_invalid_loop_target() {
        let (swarm, _router, mcp_router) = setup_test_swarm(4096).await;
        let mut spec = crate::pipeline::architect_coder_critic_preset();
        spec.max_iterations = 0;
        if let PipelineStep::Stage(ref mut s) = spec.stages[2] {
            s.loop_back_to = Some("nonexistent-stage".into());
        }
        let report = run_preflight(&spec, &swarm, &mcp_router);
        assert!(!report.ok);
        assert!(
            report
                .missing_capabilities
                .iter()
                .any(|m| m.kind == "invalid_config")
        );
        assert!(
            report
                .missing_capabilities
                .iter()
                .any(|m| m.kind == "invalid_loop_target")
        );
    }

    #[tokio::test]
    async fn critique_loop_with_max_iterations_one_sets_loop_limit_reached_without_retry() {
        let (swarm, router, mcp_router) = setup_test_swarm(4096).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let seen_nodes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let completer = Arc::new(MockCompleter {
            always_revise: true,
            calls: Arc::clone(&calls),
            seen_nodes,
        });
        let exec = Arc::new(PipelineExecutor::with_completer(
            Arc::clone(&swarm),
            router,
            mcp_router,
            completer,
        ));
        let mut spec = crate::pipeline::architect_coder_critic_preset();
        spec.max_iterations = 1;
        if let PipelineStep::Stage(ref mut s) = spec.stages[2] {
            s.max_iterations = Some(1);
        }
        let (_run_id, mut rx) = exec.start_run(spec, "one iteration only".into()).expect("pipeline starts on a coordinator");
        let mut finished = None;
        let mut retries = 0;
        while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            match ev {
                PipelineEvent::LoopRetry { .. } => retries += 1,
                PipelineEvent::PipelineFinished {
                    ok,
                    loop_limit_reached,
                    ..
                } => {
                    finished = Some((ok, loop_limit_reached));
                    break;
                }
                _ => {}
            }
        }
        let (ok, loop_limit_reached) = finished.expect("pipeline should finish");
        assert!(ok);
        assert!(loop_limit_reached);
        assert_eq!(retries, 0);
        // 1 architect + 1 coder + 1 critic = 3 calls
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn parallel_fanout_isolates_branch_panic_and_completes_sibling() {
        struct PanicBranchCompleter;
        #[async_trait]
        impl StageCompleter for PanicBranchCompleter {
            async fn complete_stage(
                &self,
                _target: &RouteTarget,
                _model: &str,
                messages: &[Value],
                _max_tokens: u64,
                _timeout: Duration,
                on_chunk: mpsc::UnboundedSender<String>,
            ) -> Result<StageCompletionOutput, String> {
                let sys = messages
                    .first()
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_str())
                    .unwrap_or("");
                if sys.contains("PANIC_BRANCH") {
                    panic!("simulated branch panic");
                }
                let _ = on_chunk.send("sibling-ok".into());
                Ok(StageCompletionOutput {
                    text: "sibling-ok".into(),
                    tool_calls: Vec::new(),
                })
            }
        }

        let (swarm, router, mcp_router) = setup_test_swarm(4096).await;
        let exec = Arc::new(PipelineExecutor::with_completer(
            Arc::clone(&swarm),
            router,
            mcp_router,
            Arc::new(PanicBranchCompleter),
        ));
        let spec = PipelineSpec {
            name: "parallel-panic-isolation".into(),
            max_iterations: 3,
            require_approval_for_mutating: true,
            strict_roles: false,
            stages: vec![PipelineStep::Parallel(
                crate::pipeline::schema::ParallelGroup {
                    group_id: "fanout".into(),
                    parallel: vec![
                        StageSpec {
                            stage_id: "ok-branch".into(),
                            role: String::new(),
                            preferred_model: Some("qwen-coder".into()),
                            required_mcp_tools: vec![],
                            required_os: None,
                            system_prompt: "OK_BRANCH".into(),
                            input_template: "{{goal}}".into(),
                            timeout_ms: 5000,
                            max_tokens: 128,
                            loop_back_to: None,
                            max_iterations: None,
                        },
                        StageSpec {
                            stage_id: "panic-branch".into(),
                            role: String::new(),
                            preferred_model: Some("qwen-coder".into()),
                            required_mcp_tools: vec![],
                            required_os: None,
                            system_prompt: "PANIC_BRANCH".into(),
                            input_template: "{{goal}}".into(),
                            timeout_ms: 5000,
                            max_tokens: 128,
                            loop_back_to: None,
                            max_iterations: None,
                        },
                    ],
                },
            )],
        };

        let (_run_id, mut rx) = exec.start_run(spec, "test panic isolation".into()).expect("pipeline starts on a coordinator");
        let mut finished = None;
        while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            if let PipelineEvent::PipelineFinished {
                ok,
                final_artifact,
                context,
                ..
            } = ev
            {
                finished = Some((ok, final_artifact, context));
                break;
            }
        }
        let (ok, final_artifact, context) =
            finished.expect("pipeline should recover from branch panic");
        assert!(ok);
        assert_eq!(final_artifact.unwrap().output, "sibling-ok");
        assert!(
            context
                .summaries
                .iter()
                .any(|s| s.contains("branch panicked"))
        );
    }
}
