//! Multi-turn tool loop and delegation depth guard.
//!
//! Ownership across agent-related modules:
//! - `tools::agent` (this module): core agent execution loop, tool loop, and
//!   [`AgentOrchestrator`] delegation depth tracking.
//! - `data::agent`: HTTP/SSE gateway adapter for `/v1/agent/completions` and
//!   `"agent": true` chat requests.
//! - `agents`: compatibility re-export of [`AgentOrchestrator`].
//!
//! Native mode sends the server's tool schema and reads structured tool
//! calls, assembling them from stream fragments. Assisted mode is for models
//! with no tool API: the prompt requires one JSON object, the reply is
//! validated, and a bad reply is sent back for another try. Either mode
//! executes the call and returns the result to the same model.

use super::approval::{ApprovalOutcome, ToolApprovalGate};
use super::capability::{self, Protocol};
use super::extract::extract_calls;
use super::format::{ToolCall, ToolResult};
use super::infer::{self, InferKind, ModelTurn};
use super::prompt::{self, NUDGE};
use super::service::ToolService;
use crate::mcp::distributed::infer_permission_tier;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

/// Bounded delegation tracker enforcing maximum nested agent call depth.
pub struct AgentOrchestrator {
    max_depth: usize,
    calls: AtomicUsize,
}

impl AgentOrchestrator {
    pub fn new(max_depth: usize) -> Self {
        Self {
            max_depth,
            calls: AtomicUsize::new(0),
        }
    }

    pub fn can_delegate(&self, depth: usize) -> bool {
        depth < self.max_depth
    }

    pub fn delegate(&self, depth: usize) -> Result<usize, &'static str> {
        if !self.can_delegate(depth) {
            return Err("max delegation depth reached");
        }
        Ok(self.calls.fetch_add(1, Ordering::SeqCst) + 1)
    }

    pub fn total_delegations(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[derive(Clone, Debug)]
pub enum ProtocolChoice {
    Auto,
    Fixed(Protocol),
}

#[derive(Clone)]
pub struct ApprovalContext {
    pub gate: Arc<ToolApprovalGate>,
    pub session_id: String,
    pub execution_id: String,
    pub timeout: Duration,
}

impl std::fmt::Debug for ApprovalContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalContext")
            .field("session_id", &self.session_id)
            .field("execution_id", &self.execution_id)
            .field("timeout", &self.timeout)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct AgentRequest {
    pub model: String,
    pub kind: InferKind,
    pub backend_name: String,
    pub protocol: ProtocolChoice,
    pub messages: Vec<Value>,
    pub workspace: PathBuf,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub timeout: Duration,
    /// When true, the task requires a verified tool artifact (QR, file, etc.).
    /// The loop will not accept a text-only answer when no tool has been called.
    pub need_artifact: bool,
    pub approval: Option<ApprovalContext>,
    pub node_id: Option<String>,
    pub node_name: Option<String>,
    /// `legacy` keeps the original loop. `ask`, `plan`, and `agent` are the IDE modes.
    pub ide_mode: super::ide_loop::IdeMode,
    /// `0` uses the configured turn limit. IDE agent runs default to 25.
    pub max_steps: usize,
    pub diff_review: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    Status { protocol: String, backend: String, model: String },
    Text { delta: String },
    ToolCallDelta { index: usize, id: String, name: String, arguments_delta: String },
    ToolRequest { id: String, name: String, arguments: Value, status: String },
    ToolStart {
        id: String,
        name: String,
        execution_id: String,
        session_id: String,
        arguments: Value,
        timestamp_ms: u64,
    },
    ToolApprovalRequired {
        approval_id: String,
        id: String,
        name: String,
        execution_id: String,
        session_id: String,
        arguments: Value,
        permission_tier: String,
        reason: String,
        expires_at_ms: u64,
        timestamp_ms: u64,
    },
    ToolResult {
        id: String,
        name: String,
        ok: bool,
        output: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval_state: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stdout: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stderr: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp_ms: Option<u64>,
    },
    ToolError {
        id: String,
        name: String,
        execution_id: String,
        session_id: String,
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stderr: Option<String>,
        approval_state: String,
        duration_ms: u64,
        timestamp_ms: u64,
    },
    Telemetry {
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node_name: Option<String>,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_generated: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_per_sec: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttft_ms: Option<u64>,
        total_duration_ms: u64,
        tool_duration_ms: u64,
        final_sample: bool,
    },
    Error { message: String },
    Done { content: String, turns: usize, protocol: String },
    PhaseChange { phase: String },
    PlanReady { plan: Value },
    FileChanged { path: String, turn_id: String },
    VerifyResult { command: String, exit_code: i32, ok: bool, output: String },
    CheckpointCreated { turn_id: String },
    TurnComplete { turn_id: String, content: String },
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub async fn run(service: &ToolService, request: AgentRequest, events: mpsc::Sender<AgentEvent>) {
    let mut protocol = match resolve_protocol(service, &request, &events).await {
        Ok(protocol) => protocol,
        Err(message) => {
            let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
            let _ = events.send(AgentEvent::Done { content: String::new(), turns: 0, protocol: "unknown".into() }).await;
            return;
        }
    };
    let _ = events
        .send(AgentEvent::Status {
            protocol: protocol.as_str().into(),
            backend: request.backend_name.clone(),
            model: request.model.clone(),
        })
        .await;

    let definitions: Vec<_> = service
        .agent_definitions()
        .into_iter()
        .filter(|tool| super::ide_loop::tool_visible(request.ide_mode, &tool.name))
        .collect();
    let schemas: Vec<Value> = definitions.iter().map(openai_tool).collect();
    let mut messages = request.messages.clone();
    install_guidance(&mut messages, protocol, &schemas, &request.workspace, request.ide_mode);

    let policy = service.policy_for(&request.workspace);
    let limits = service.limits();
    let orchestrator = AgentOrchestrator::new(limits.max_turns);
    let mut turn = 0usize;
    let mut tool_calls_used = 0usize;
    let mut bad_format = 0usize;
    let mut finish_rejects = 0usize;
    let mut failures = Failures::default();
    let mut outcomes: Vec<Outcome> = Vec::new();
    let offered: Vec<String> = definitions.iter().map(|tool| tool.name.clone()).collect();
    let mut final_text = String::new();
    let mut ide = IdeRuntime {
        mode: request.ide_mode,
        turn_id: uuid::Uuid::new_v4().simple().to_string(),
        checkpointed: false,
        mutated: false,
        repairs: 0,
        guard: super::ide_loop::LoopGuard::default(),
        verify_cmd: None,
        halt: false,
        stop_note: None,
    };
    if request.ide_mode != crate::tools::ide_loop::IdeMode::Legacy {
        let phase = match request.ide_mode {
            super::ide_loop::IdeMode::Plan | super::ide_loop::IdeMode::Ask => "planning",
            _ => "editing",
        };
        let _ = events.send(AgentEvent::PhaseChange { phase: phase.into() }).await;
    }
    let run_started = Instant::now();
    let mut first_ttft_ms: Option<u64> = None;
    let mut total_tokens_generated: Option<u64> = None;
    let mut total_tool_duration_ms: u64 = 0;

    let execution_id = request
        .approval
        .as_ref()
        .map(|a| a.execution_id.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let session_id = request
        .approval
        .as_ref()
        .map(|a| a.session_id.clone())
        .unwrap_or_default();

    loop {
        if events.is_closed() {
            return;
        }
        messages = super::assemble::prune_messages(&messages, 6, 24_000);
        if request.max_steps > 0 && turn >= request.max_steps {
            let message = format!("stopped: max_steps {} reached", request.max_steps);
            let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
            final_text = message;
            break;
        }
        if orchestrator.delegate(turn).is_err() {
            let message = format!("stopped: turn limit {} reached", limits.max_turns);
            let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
            final_text = message;
            break;
        }
        let tools = match protocol {
            Protocol::Native => Some(schemas.as_slice()),
            Protocol::Assisted => None,
        };
        let Some(completed) = until_disconnect(
            &events,
            infer::complete(
                service.http(),
                &request.kind,
                &request.model,
                &messages,
                tools,
                request.timeout,
                request.temperature,
                // The client's max_tokens is forwarded unchanged. Omitting it
                // leaves the model's own context window in place.
                request.max_tokens,
                |delta| {
                    if delta.tool_index.is_some() && !delta.arguments_delta.is_empty() {
                        let _ = events.try_send(AgentEvent::ToolCallDelta {
                            index: delta.tool_index.unwrap_or(0),
                            id: delta.tool_id,
                            name: delta.tool_name,
                            arguments_delta: delta.arguments_delta,
                        });
                    }
                },
            ),
        )
        .await
        else {
            return;
        };

        let model_turn = match completed {
            Ok(turn) => turn,
            Err(message) => {
                let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
                final_text = message;
                break;
            }
        };
        turn += 1;
        if first_ttft_ms.is_none() {
            first_ttft_ms = model_turn.ttft_ms;
        }
        if let Some(ct) = model_turn.completion_tokens {
            total_tokens_generated = Some(total_tokens_generated.unwrap_or(0).saturating_add(ct));
        }
        emit_telemetry(
            &events,
            &request,
            total_tokens_generated,
            first_ttft_ms,
            run_started.elapsed().as_millis() as u64,
            total_tool_duration_ms,
            false,
        )
        .await;

        match protocol {
            Protocol::Native => match native_step(&model_turn, turn) {
                NativeStep::Answer(text) => {
                    let cleaned = super::extract::strip_think(&text);
                    let must_retry_tool = request.need_artifact && tool_calls_used == 0;
                    let retry_broken =
                        cleaned.trim().is_empty() || super::extract::looks_like_broken_call(&text);
                    let can_retry = bad_format < limits.max_format_retries
                        && (must_retry_tool || (!model_turn.truncated && retry_broken));
                    if can_retry {
                        bad_format += 1;
                        record_parse_error(&events, &mut messages, &text, turn).await;
                        messages.push(json!({"role":"assistant","content": text}));
                        if matches!(request.protocol, ProtocolChoice::Fixed(Protocol::Native)) {
                            messages.push(json!({"role":"user","content": "That reply did not call a tool. Call one tool with the tool API. Do not describe the command in prose."}));
                        } else {
                            protocol = Protocol::Assisted;
                            install_guidance(&mut messages, protocol, &schemas, &request.workspace, request.ide_mode);
                            messages.push(json!({"role":"user","content": NUDGE}));
                        }
                        let _ = events
                            .send(AgentEvent::Error { message: "reply did not call a tool; asking the model to retry".into() })
                            .await;
                        continue;
                    }
                    if request.need_artifact && tool_calls_used == 0 {
                        let message: String = "task requires a tool artifact but the model would not call a tool".into();
                        let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
                        final_text = message;
                        break;
                    }
                    if request.ide_mode == super::ide_loop::IdeMode::Plan
                        && let Some(plan) = super::ide_loop::parse_plan(&text)
                    {
                        let _ = events.send(AgentEvent::PlanReady { plan: plan.clone() }).await;
                        final_text = plan.to_string();
                        let _ = events.send(AgentEvent::Text { delta: final_text.clone() }).await;
                        break;
                    }
                    if hold_finish(&mut messages, &mut finish_rejects, limits.max_format_retries, &text, &text, true, &request.workspace, &outcomes, &events).await {
                        continue;
                    }
                    if consider_finish(&request, &mut ide, &mut messages, &policy, &events).await {
                        continue;
                    }
                    if let Some(note) = ide.stop_note.take() {
                        final_text = note;
                        let _ = events.send(AgentEvent::Text { delta: final_text.clone() }).await;
                        break;
                    }
                    if !text.is_empty() {
                        let _ = events.send(AgentEvent::Text { delta: text.clone() }).await;
                    }
                    final_text = text;
                    break;
                }
                NativeStep::Calls { structured, mut calls } => {
                    if !structured && calls.len() > 1 {
                        calls.truncate(1);
                    }
                    if tool_calls_used + calls.len() > limits.max_tool_calls {
                        let message = format!("stopped: tool call limit {} reached", limits.max_tool_calls);
                        let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
                        final_text = message;
                        break;
                    }
                    if let Some(message) = failures.block(&calls, limits.max_identical) {
                        if let Some(done) = verified_qr(&outcomes) {
                            final_text = done.clone();
                            let _ = events.send(AgentEvent::Text { delta: done }).await;
                        } else {
                            let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
                            final_text = message;
                        }
                        break;
                    }
                    tool_calls_used += calls.len();
                    if structured {
                        messages.push(native_assistant(&model_turn.content, &calls));
                    } else {
                        messages.push(json!({"role":"assistant","content": model_turn.content}));
                    }
                    let mut finished = false;
                    let mut rejected_finish = false;
                    for call in &calls {
                        if verified_qr(&outcomes).is_some() && qr_is_the_task(&request.messages) {
                            break;
                        }
                        if call.name == "finish" {
                            let summary = call.arguments.get("summary").and_then(|v| v.as_str()).unwrap_or("finished").to_string();
                            if hold_finish(&mut messages, &mut finish_rejects, limits.max_format_retries, &summary, &summary, false, &request.workspace, &outcomes, &events).await {
                                rejected_finish = true;
                                break;
                            }
                            if consider_finish(&request, &mut ide, &mut messages, &policy, &events).await {
                                rejected_finish = true;
                                break;
                            }
                            if let Some(note) = ide.stop_note.take() {
                                final_text = note;
                                let _ = events.send(AgentEvent::Text { delta: final_text.clone() }).await;
                                finished = true;
                                break;
                            }
                            final_text = summary;
                            if !final_text.is_empty() {
                                let _ = events.send(AgentEvent::Text { delta: final_text.clone() }).await;
                            }
                            let _ = events.send(done_request(call)).await;
                            finished = true;
                            break;
                        }
                        let Some((result, tool_ms)) = execute_one(
                            service,
                            &policy,
                            call,
                            &events,
                            &mut failures,
                            &offered,
                            &request.workspace,
                            request.approval.as_ref(),
                            &execution_id,
                            &session_id,
                            &mut ide,
                        )
                        .await
                        else {
                            return;
                        };
                        if ide.halt {
                            let message = format!(
                                "stopped: `{}` failed twice with the same arguments. Change the call or try a different tool.",
                                call.name
                            );
                            let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
                            final_text = message;
                            break;
                        }
                        total_tool_duration_ms = total_tool_duration_ms.saturating_add(tool_ms);
                        outcomes.push(Outcome { name: result.name.clone(), ok: result.ok, output: result.output.clone() });
                        if structured {
                            messages.push(json!({
                                "role": "tool",
                                "tool_call_id": result.id,
                                "content": result.output,
                            }));
                        } else {
                            messages.push(prompt::tool_result_message(&result.name, &result.output, result.ok));
                        }
                    }
                    if ide.halt {
                        break;
                    }
                    if rejected_finish {
                        continue;
                    }
                    if let Some(done) = finish_if_qr_ready(&outcomes, &request.messages) {
                        final_text = done.clone();
                        let _ = events.send(AgentEvent::Text { delta: done }).await;
                        break;
                    }
                    if finished {
                        break;
                    }
                }
            },
            Protocol::Assisted => {
                let extracted = extract_calls(&model_turn.content, &format!("call_{turn}"));
                let finish = extracted.iter().find(|call| call.name == "finish").cloned();
                let mut calls: Vec<ToolCall> = extracted.into_iter().filter(|call| call.name != "finish").collect();
                // One recovered action per turn, so the model sees that result
                // before it chooses the next action.
                if calls.len() > 1 {
                    calls.truncate(1);
                }
                if calls.is_empty() {
                    if let Some(call) = finish {
                        let summary = call
                            .arguments
                            .get("summary")
                            .and_then(|v| v.as_str())
                            .unwrap_or("finished")
                            .to_string();
                        if hold_finish(
                            &mut messages,
                            &mut finish_rejects,
                            limits.max_format_retries,
                            &summary,
                            &model_turn.content,
                            true,
                            &request.workspace,
                            &outcomes,
                            &events,
                        )
                        .await
                        {
                            continue;
                        }
                        if consider_finish(&request, &mut ide, &mut messages, &policy, &events).await {
                            continue;
                        }
                        if let Some(note) = ide.stop_note.take() {
                            final_text = note;
                            let _ = events.send(AgentEvent::Text { delta: final_text.clone() }).await;
                            break;
                        }
                        final_text = summary;
                        if !final_text.is_empty() {
                            let _ = events.send(AgentEvent::Text { delta: final_text.clone() }).await;
                        }
                        break;
                    }
                    let cleaned = super::extract::strip_think(&model_turn.content);
                    let must_retry_tool = request.need_artifact && tool_calls_used == 0;
                    let retry_broken = cleaned.trim().is_empty()
                        || super::extract::looks_like_broken_call(&model_turn.content);
                    if must_retry_tool || retry_broken {
                        bad_format += 1;
                        record_parse_error(&events, &mut messages, &model_turn.content, turn).await;
                        if bad_format > limits.max_format_retries || model_turn.truncated {
                            if request.need_artifact && tool_calls_used == 0 {
                                let message: String =
                                    "task requires a tool artifact but the model would not call a tool"
                                        .into();
                                let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
                                final_text = message;
                                break;
                            }
                            final_text = if model_turn.content.trim().is_empty() {
                                "model stopped without a tool call".into()
                            } else {
                                model_turn.content.clone()
                            };
                            if !final_text.is_empty() {
                                let _ = events.send(AgentEvent::Text { delta: final_text.clone() }).await;
                            }
                            break;
                        }
                        messages.push(json!({"role":"assistant","content": model_turn.content}));
                        messages.push(json!({"role":"user","content": NUDGE}));
                        let _ = events
                            .send(AgentEvent::Error {
                                message: "reply was not a tool call; asking the model to retry".into(),
                            })
                            .await;
                    } else {
                        if hold_finish(
                            &mut messages,
                            &mut finish_rejects,
                            limits.max_format_retries,
                            &model_turn.content,
                            &model_turn.content,
                            true,
                            &request.workspace,
                            &outcomes,
                            &events,
                        )
                        .await
                        {
                            continue;
                        }
                        if consider_finish(&request, &mut ide, &mut messages, &policy, &events).await {
                            continue;
                        }
                        if let Some(note) = ide.stop_note.take() {
                            final_text = note;
                            let _ = events.send(AgentEvent::Text { delta: final_text.clone() }).await;
                            break;
                        }
                        final_text = model_turn.content.clone();
                        if !final_text.is_empty() {
                            let _ = events.send(AgentEvent::Text { delta: final_text.clone() }).await;
                        }
                        break;
                    }
                } else {
                    bad_format = 0;
                    if tool_calls_used + calls.len() > limits.max_tool_calls {
                        let message = format!("stopped: tool call limit {} reached", limits.max_tool_calls);
                        let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
                        final_text = message;
                        break;
                    }
                    if let Some(message) = failures.block(&calls, limits.max_identical) {
                        if let Some(done) = verified_qr(&outcomes) {
                            final_text = done.clone();
                            let _ = events.send(AgentEvent::Text { delta: done }).await;
                        } else {
                            let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
                            final_text = message;
                        }
                        break;
                    }
                    tool_calls_used += calls.len();
                    messages.push(json!({"role":"assistant","content": model_turn.content}));
                    for call in &calls {
                        if verified_qr(&outcomes).is_some() && qr_is_the_task(&request.messages) {
                            break;
                        }
                        let Some((result, tool_ms)) = execute_one(
                            service,
                            &policy,
                            call,
                            &events,
                            &mut failures,
                            &offered,
                            &request.workspace,
                            request.approval.as_ref(),
                            &execution_id,
                            &session_id,
                            &mut ide,
                        )
                        .await
                        else {
                            return;
                        };
                        if ide.halt {
                            let message = format!(
                                "stopped: `{}` failed twice with the same arguments. Change the call or try a different tool.",
                                call.name
                            );
                            let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
                            final_text = message;
                            break;
                        }
                        total_tool_duration_ms = total_tool_duration_ms.saturating_add(tool_ms);
                        outcomes.push(Outcome { name: result.name.clone(), ok: result.ok, output: result.output.clone() });
                        messages.push(prompt::tool_result_message(&result.name, &result.output, result.ok));
                    }
                    if ide.halt {
                        break;
                    }
                    if let Some(done) = finish_if_qr_ready(&outcomes, &request.messages) {
                        final_text = done.clone();
                        let _ = events.send(AgentEvent::Text { delta: done }).await;
                        break;
                    }
                }
            }
        }
    }

    emit_telemetry(
        &events,
        &request,
        total_tokens_generated,
        first_ttft_ms,
        run_started.elapsed().as_millis() as u64,
        total_tool_duration_ms,
        true,
    )
    .await;

    if request.ide_mode != crate::tools::ide_loop::IdeMode::Legacy {
        let _ = events
            .send(AgentEvent::TurnComplete { turn_id: ide.turn_id.clone(), content: final_text.clone() })
            .await;
    }
    let _ = events
        .send(AgentEvent::Done { content: final_text, turns: turn, protocol: protocol.as_str().into() })
        .await;
}

async fn emit_telemetry(
    events: &mpsc::Sender<AgentEvent>,
    request: &AgentRequest,
    tokens_generated: Option<u64>,
    ttft_ms: Option<u64>,
    total_duration_ms: u64,
    tool_duration_ms: u64,
    final_sample: bool,
) {
    let tokens_per_sec = match tokens_generated {
        Some(tokens) if tokens > 0 && total_duration_ms > 0 => {
            Some((tokens as f64) / (total_duration_ms as f64 / 1000.0))
        }
        _ => None,
    };
    let _ = events
        .send(AgentEvent::Telemetry {
            scope: "agent".into(),
            node_id: request.node_id.clone(),
            node_name: request.node_name.clone(),
            model: request.model.clone(),
            tokens_generated,
            tokens_per_sec,
            ttft_ms,
            total_duration_ms,
            tool_duration_ms,
            final_sample,
        })
        .await;
}

enum NativeStep {
    Answer(String),
    Calls { structured: bool, calls: Vec<ToolCall> },
}

fn native_step(turn: &ModelTurn, n: usize) -> NativeStep {
    let structured: Vec<ToolCall> = turn
        .tool_calls
        .iter()
        .filter(|call| !call.name.is_empty())
        .cloned()
        .collect();
    if !structured.is_empty() {
        return NativeStep::Calls { structured: true, calls: structured };
    }
    let recovered = extract_calls(&turn.content, &format!("call_{n}"));
    if recovered.is_empty() {
        return NativeStep::Answer(turn.content.clone());
    }
    if recovered.iter().all(|call| call.name == "finish") {
        let summary = recovered[0].arguments.get("summary").and_then(|v| v.as_str()).unwrap_or("").to_string();
        return NativeStep::Answer(if summary.is_empty() { turn.content.clone() } else { summary });
    }
    let calls: Vec<ToolCall> = recovered.into_iter().filter(|call| call.name != "finish").collect();
    if calls.is_empty() {
        return NativeStep::Answer(turn.content.clone());
    }
    NativeStep::Calls { structured: false, calls }
}

async fn record_parse_error(events: &mpsc::Sender<AgentEvent>, messages: &mut Vec<Value>, text: &str, turn: usize) {
    let Some(call) = super::extract::structured_parse_error(text, &format!("parse_{turn}")) else {
        return;
    };
    let output = call
        .parse_error
        .clone()
        .unwrap_or_else(|| "could not parse a tool call".to_string());
    let _ = events
        .send(AgentEvent::ToolResult {
            id: call.id,
            name: call.name,
            ok: false,
            output: output.clone(),
            preview: None,
            execution_id: None,
            session_id: None,
            approval_state: Some("not_required".into()),
            stdout: None,
            stderr: Some(output.clone()),
            duration_ms: Some(0),
            timestamp_ms: Some(epoch_ms()),
        })
        .await;
    messages.push(prompt::tool_result_message("tool_call", &output, false));
}

fn done_request(call: &ToolCall) -> AgentEvent {
    AgentEvent::ToolRequest {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments: call.arguments.clone(),
        status: "finished".into(),
    }
}

struct IdeRuntime {
    mode: super::ide_loop::IdeMode,
    turn_id: String,
    checkpointed: bool,
    mutated: bool,
    repairs: u8,
    guard: super::ide_loop::LoopGuard,
    verify_cmd: Option<String>,
    halt: bool,
    stop_note: Option<String>,
}

/// `true` means the loop should take another step (verification asked for a fix).
async fn consider_finish(
    request: &AgentRequest,
    ide: &mut IdeRuntime,
    messages: &mut Vec<Value>,
    policy: &super::sandbox::SandboxPolicy,
    events: &mpsc::Sender<AgentEvent>,
) -> bool {
    if ide.mode == super::ide_loop::IdeMode::Agent && ide.mutated {
        let _ = events.send(AgentEvent::PhaseChange { phase: "verifying".into() }).await;
    }
    let (mut decision, mut message) = super::ide_loop::finish_gate(
        ide.mode,
        ide.mutated,
        &mut ide.repairs,
        &request.workspace,
        policy,
        &mut ide.verify_cmd,
    )
    .await;
    if ide.mode == super::ide_loop::IdeMode::Agent && ide.mutated && !message.is_empty() {
        let ok = matches!(decision, super::ide_loop::FinishDecision::Accept);
        let _ = events
            .send(AgentEvent::VerifyResult {
                command: ide.verify_cmd.clone().unwrap_or_default(),
                exit_code: if ok { 0 } else { 1 },
                ok,
                output: message.clone(),
            })
            .await;
    }
    if request.diff_review
        && matches!(decision, super::ide_loop::FinishDecision::Accept)
        && ide.checkpointed
        && let Ok(turn) = crate::ide::checkpoint::diff(&request.workspace, &ide.turn_id)
    {
            let text = turn.files.iter().map(|file| file.diff.as_str()).collect::<Vec<_>>().join("\n");
            let review = crate::orchestrator::consensus::review_diff(&text);
            let _ = events
                .send(AgentEvent::VerifyResult {
                    command: "diff-review".into(),
                    exit_code: if review.approved { 0 } else { 1 },
                    ok: review.approved,
                    output: review.summary.clone(),
                })
                .await;
            if !review.approved {
                ide.repairs = ide.repairs.saturating_add(1);
                message = format!("DIFF REVIEW FAILED: {}", review.summary);
                decision = if ide.repairs >= 3 {
                    super::ide_loop::FinishDecision::Stopped
                } else {
                    super::ide_loop::FinishDecision::Repair
                };
            }
    }
    match decision {
        super::ide_loop::FinishDecision::Accept => false,
        super::ide_loop::FinishDecision::Repair => {
            let _ = events.send(AgentEvent::PhaseChange { phase: "fixing".into() }).await;
            messages.push(json!({"role":"user","content": message}));
            true
        }
        super::ide_loop::FinishDecision::Stopped => {
            ide.stop_note = Some(message);
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_one(
    service: &ToolService,
    policy: &super::sandbox::SandboxPolicy,
    call: &ToolCall,
    events: &mpsc::Sender<AgentEvent>,
    failures: &mut Failures,
    offered: &[String],
    workspace: &Path,
    approval: Option<&ApprovalContext>,
    execution_id: &str,
    session_id: &str,
    ide: &mut IdeRuntime,
) -> Option<(ToolResult, u64)> {
    let args = if call.arguments.is_null() {
        json!({})
    } else {
        call.arguments.clone()
    };
    let ts = epoch_ms();
    let _ = events
        .send(AgentEvent::ToolStart {
            id: call.id.clone(),
            name: call.name.clone(),
            execution_id: execution_id.to_string(),
            session_id: session_id.to_string(),
            arguments: args.clone(),
            timestamp_ms: ts,
        })
        .await;
    let _ = events
        .send(AgentEvent::ToolRequest {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: args.clone(),
            status: "running".into(),
        })
        .await;

    if let Some(error) = &call.parse_error {
        let out = format!("{error}. Raw arguments: {}", clip(&call.arguments_raw, 400));
        let res = ToolResult {
            id: call.id.clone(),
            name: call.name.clone(),
            ok: false,
            output: out.clone(),
        };
        failures.observe(call, false);
        emit_tool_failure(events, &res, execution_id, session_id, "not_required", 0, &out).await;
        return Some((res, 0));
    }
    if let Err(message) = super::ide_loop::authorize(ide.mode, &call.name) {
        let res = ToolResult { id: call.id.clone(), name: call.name.clone(), ok: false, output: message.clone() };
        failures.observe(call, false);
        emit_tool_failure(events, &res, execution_id, session_id, "not_required", 0, &message).await;
        return Some((res, 0));
    }
    if super::ide_loop::is_mutation(&call.name) && ide.mode == super::ide_loop::IdeMode::Agent && !ide.checkpointed {
        match crate::ide::checkpoint::create(workspace, &ide.turn_id) {
            Ok(_) => {
                ide.checkpointed = true;
                let _ = events.send(AgentEvent::CheckpointCreated { turn_id: ide.turn_id.clone() }).await;
            }
            Err(message) => {
                let res = ToolResult { id: call.id.clone(), name: call.name.clone(), ok: false, output: message.clone() };
                emit_tool_failure(events, &res, execution_id, session_id, "not_required", 0, &message).await;
                return Some((res, 0));
            }
        }
    }
    if call.name.is_empty() {
        let out = "tool call has no name".to_string();
        let res = ToolResult {
            id: call.id.clone(),
            name: call.name.clone(),
            ok: false,
            output: out.clone(),
        };
        failures.observe(call, false);
        emit_tool_failure(events, &res, execution_id, session_id, "not_required", 0, &out).await;
        return Some((res, 0));
    }

    let mut approval_state = "not_required".to_string();
    if let Some(ctx) = approval {
        let safety = service.tool_safety(&call.name);
        if ToolApprovalGate::requires_approval(&call.name, safety) {
            let tier = infer_permission_tier(&call.name, safety, None);
            let args_hash = ToolApprovalGate::hash_arguments(&args);
            let (handle, rx) = ctx.gate.request(
                ctx.session_id.clone(),
                ctx.execution_id.clone(),
                call.name.clone(),
                args_hash,
                tier,
                ctx.timeout,
            );
            let _ = events
                .send(AgentEvent::ToolApprovalRequired {
                    approval_id: handle.approval_id.clone(),
                    id: call.id.clone(),
                    name: call.name.clone(),
                    execution_id: ctx.execution_id.clone(),
                    session_id: ctx.session_id.clone(),
                    arguments: args.clone(),
                    permission_tier: tier.as_str().to_string(),
                    reason: format!("{} requires explicit user approval ({})", call.name, tier.as_str()),
                    expires_at_ms: handle.expires_at_ms,
                    timestamp_ms: epoch_ms(),
                })
                .await;
            let outcome = until_disconnect(
                events,
                ToolApprovalGate::wait_for_decision(handle, rx, ctx.timeout),
            )
            .await?;
            match outcome {
                ApprovalOutcome::Approved => {
                    approval_state = "approved".to_string();
                }
                ApprovalOutcome::Denied => {
                    approval_state = "denied".to_string();
                    let msg = format!("execution denied by user for `{}`", call.name);
                    let res = ToolResult {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        ok: false,
                        output: msg.clone(),
                    };
                    failures.observe(call, false);
                    emit_tool_failure(events, &res, execution_id, session_id, &approval_state, 0, &msg).await;
                    return Some((res, 0));
                }
                ApprovalOutcome::TimedOut => {
                    approval_state = "timed_out".to_string();
                    let msg = format!("approval timed out for `{}` (fail-closed)", call.name);
                    let res = ToolResult {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        ok: false,
                        output: msg.clone(),
                    };
                    failures.observe(call, false);
                    emit_tool_failure(events, &res, execution_id, session_id, &approval_state, 0, &msg).await;
                    return Some((res, 0));
                }
                ApprovalOutcome::Cancelled => {
                    approval_state = "cancelled".to_string();
                    let msg = format!("approval cancelled for `{}`", call.name);
                    let res = ToolResult {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        ok: false,
                        output: msg.clone(),
                    };
                    emit_tool_failure(events, &res, execution_id, session_id, &approval_state, 0, &msg).await;
                    return Some((res, 0));
                }
            }
        }
    }

    let tool_started = Instant::now();
    let mut result = until_disconnect(events, service.execute(policy, call)).await?;
    let tool_duration_ms = tool_started.elapsed().as_millis() as u64;
    if result.ok && matches!(call.name.as_str(), "write_file" | "edit_file" | "delete_file") {
        ide.mutated = true;
        if let Some(path) = call.arguments.get("path").and_then(|v| v.as_str()) {
            if ide.checkpointed && call.name == "write_file" {
                let _ = crate::ide::checkpoint::note_created(workspace, &ide.turn_id, path);
            }
            let _ = events
                .send(AgentEvent::FileChanged { path: path.to_string(), turn_id: ide.turn_id.clone() })
                .await;
        }
    }
    if ide.mode != crate::tools::ide_loop::IdeMode::Legacy
        && matches!(
            ide.guard.observe(&call.name, &call.arguments.to_string(), result.ok),
            super::ide_loop::LoopAction::Halt
        )
    {
        ide.halt = true;
    }

    let seen = failures.observe(call, result.ok);
    if !result.ok
        && seen >= 2
        && let Some(hint) = corrective_hint(&result.output, offered, workspace.join(".venv").is_dir())
    {
        result.output.push('\n');
        result.output.push_str(&hint);
    }
    let preview = png_preview(workspace, &result.output);
    let clipped = clip(&result.output, 4000);
    let (stdout, stderr) = split_tool_streams(&clipped, result.ok);
    let _ = events
        .send(AgentEvent::ToolResult {
            id: result.id.clone(),
            name: result.name.clone(),
            ok: result.ok,
            output: clipped.clone(),
            preview,
            execution_id: Some(execution_id.to_string()),
            session_id: Some(session_id.to_string()),
            approval_state: Some(approval_state.clone()),
            stdout,
            stderr: stderr.clone(),
            duration_ms: Some(tool_duration_ms),
            timestamp_ms: Some(epoch_ms()),
        })
        .await;
    if !result.ok {
        let _ = events
            .send(AgentEvent::ToolError {
                id: result.id.clone(),
                name: result.name.clone(),
                execution_id: execution_id.to_string(),
                session_id: session_id.to_string(),
                error: clipped,
                stderr,
                approval_state,
                duration_ms: tool_duration_ms,
                timestamp_ms: epoch_ms(),
            })
            .await;
    }
    Some((result, tool_duration_ms))
}

async fn emit_tool_failure(
    events: &mpsc::Sender<AgentEvent>,
    result: &ToolResult,
    execution_id: &str,
    session_id: &str,
    approval_state: &str,
    duration_ms: u64,
    message: &str,
) {
    let now = epoch_ms();
    let _ = events
        .send(AgentEvent::ToolError {
            id: result.id.clone(),
            name: result.name.clone(),
            execution_id: execution_id.to_string(),
            session_id: session_id.to_string(),
            error: message.to_string(),
            stderr: Some(message.to_string()),
            approval_state: approval_state.to_string(),
            duration_ms,
            timestamp_ms: now,
        })
        .await;
    let _ = events
        .send(AgentEvent::ToolResult {
            id: result.id.clone(),
            name: result.name.clone(),
            ok: false,
            output: message.to_string(),
            preview: None,
            execution_id: Some(execution_id.to_string()),
            session_id: Some(session_id.to_string()),
            approval_state: Some(approval_state.to_string()),
            stdout: None,
            stderr: Some(message.to_string()),
            duration_ms: Some(duration_ms),
            timestamp_ms: Some(now),
        })
        .await;
}

fn split_tool_streams(output: &str, ok: bool) -> (Option<String>, Option<String>) {
    if let Some((out_part, err_part)) = output.split_once("\nstderr:\n") {
        let stdout = out_part.strip_prefix("stdout:\n").unwrap_or(out_part).trim();
        let stderr = err_part.trim();
        return (
            (!stdout.is_empty()).then(|| stdout.to_string()),
            (!stderr.is_empty()).then(|| stderr.to_string()),
        );
    }
    if ok {
        ((!output.is_empty()).then(|| output.to_string()), None)
    } else {
        (None, (!output.is_empty()).then(|| output.to_string()))
    }
}

/// Returns true when the summary overclaims and the model should try again.
#[allow(clippy::too_many_arguments)]
async fn hold_finish(
    messages: &mut Vec<Value>,
    rejects: &mut usize,
    max_rejects: usize,
    summary: &str,
    assistant: &str,
    record_assistant: bool,
    workspace: &Path,
    outcomes: &[Outcome],
    events: &mpsc::Sender<AgentEvent>,
) -> bool {
    let Some(problem) = finish_problem(summary, workspace, outcomes) else {
        return false;
    };
    if *rejects >= max_rejects {
        return false;
    }
    *rejects += 1;
    if record_assistant {
        messages.push(json!({"role":"assistant","content": assistant}));
    }
    messages.push(json!({"role":"user","content": format!(
        "[TOOL RESULT] (ERROR) finish\n{problem}\nDo not claim a file, a command, or a check that a tool result does not show. Reply with one tool call, or finish with only what the results show."
    )}));
    let _ = events.send(AgentEvent::Error { message: problem }).await;
    true
}

struct Outcome {
    name: String,
    ok: bool,
    output: String,
}

fn verified_qr(outcomes: &[Outcome]) -> Option<String> {
    outcomes.iter().rev().find(|item| item.ok && item.name == "qr_generate" && item.output.contains("verified png")).map(|item| item.output.clone())
}

fn qr_is_the_task(messages: &[Value]) -> bool {
    let Some(text) = messages.iter().rev().find_map(|message| {
        (message.get("role").and_then(|role| role.as_str()) == Some("user")).then(|| message.get("content").and_then(|content| content.as_str()).unwrap_or(""))
    }) else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    lower.contains("qr") && !["implement", "refactor", "function", "readme", "edit the", "add a test"].iter().any(|word| lower.contains(word))
}

fn finish_if_qr_ready(outcomes: &[Outcome], messages: &[Value]) -> Option<String> {
    if !qr_is_the_task(messages) {
        return None;
    }
    verified_qr(outcomes)
}

fn png_preview(workspace: &Path, output: &str) -> Option<String> {
    if !output.contains("verified png") {
        return None;
    }
    let relative = output.lines().find_map(|line| line.strip_prefix("wrote ").map(str::trim))?;
    if !relative.ends_with(".png") {
        return None;
    }
    let path = super::sandbox::resolve(workspace, relative).ok()?;
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() > 200_000 || super::qr::verify_png(&bytes).is_err() {
        return None;
    }
    use base64::Engine;
    Some(format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

#[derive(Default)]
struct Failures {
    counts: HashMap<u64, usize>,
}

impl Failures {
    fn block(&self, calls: &[ToolCall], max_identical: usize) -> Option<String> {
        for call in calls {
            let seen = self.counts.get(&fingerprint(&call.name, &call.arguments_raw)).copied().unwrap_or(0);
            if seen >= max_identical {
                return Some(format!(
                    "stopped: `{0}` failed with the same arguments {1} times",
                    call.name, seen
                ));
            }
        }
        None
    }

    fn observe(&mut self, call: &ToolCall, ok: bool) -> usize {
        let key = fingerprint(&call.name, &call.arguments_raw);
        if ok {
            self.counts.insert(key, 0);
            return 0;
        }
        let seen = self.counts.get(&key).copied().unwrap_or(0) + 1;
        self.counts.insert(key, seen);
        seen
    }
}

/// A finish summary may only mention paths that exist, and may only claim a
/// command succeeded when `run_command` has already succeeded.
fn finish_problem(summary: &str, workspace: &Path, outcomes: &[Outcome]) -> Option<String> {
    let mut missing = Vec::new();
    for path in mentioned_paths(summary) {
        if claimed_present(summary, &path) && !workspace_has(workspace, &path) {
            missing.push(path);
        }
    }
    if !missing.is_empty() {
        return Some(format!(
            "these paths are not in the workspace: {}. Check with a tool before finishing.",
            missing.join(", ")
        ));
    }
    if claims_command_success(summary) && !outcomes.iter().any(|item| item.name == "run_command" && item.ok) {
        return Some("the summary says a command succeeded, and no successful run_command is in the trace".into());
    }
    None
}

fn mentioned_paths(summary: &str) -> Vec<String> {
    let mut out = Vec::new();
    for token in summary.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}')) {
        let token = token.trim_matches(|c: char| matches!(c, '.' | ':' | '!' | '?'));
        if token.is_empty() || token.contains("://") || token.starts_with("http") {
            continue;
        }
        let ext = token.rsplit('.').next().unwrap_or("");
        let file = matches!(ext, "py" | "png" | "txt" | "rs" | "js" | "ts" | "json" | "toml" | "md" | "html" | "css" | "sh" | "svg" | "jpg" | "jpeg");
        if (file || token.contains('/') || token.contains('\\')) && !out.iter().any(|seen| seen == token) {
            out.push(token.to_string());
        }
    }
    out
}

fn claimed_present(summary: &str, path: &str) -> bool {
    let lower = summary.to_ascii_lowercase();
    let path_l = path.to_ascii_lowercase();
    let Some(idx) = lower.find(&path_l) else { return true };
    let start = idx.saturating_sub(48);
    let end = (idx + path_l.len() + 24).min(lower.len());
    let window = &lower[start..end];
    ![" not ", "missing", "failed", "cannot", "could not", "unable", "without ", "no such", "not created"].iter().any(|needle| window.contains(needle))
}

fn workspace_has(root: &Path, user_path: &str) -> bool {
    if user_path.split(['/', '\\']).any(|part| part == "..") {
        return false;
    }
    let relative = user_path.trim_start_matches("./").trim_start_matches('/');
    root.join(relative).exists()
}

fn claims_command_success(summary: &str) -> bool {
    let lower = summary.to_ascii_lowercase();
    ["verified", "successfully", "ran the", "executed", "installed"].iter().any(|needle| lower.contains(needle))
}

fn corrective_hint(output: &str, offered: &[String], venv: bool) -> Option<String> {
    let lower = output.to_ascii_lowercase();
    if lower.contains("externally-managed-environment") {
        return Some("Create .venv in the workspace with `python3 -m venv .venv` and install with `.venv/bin/pip`. Do not use system pip.".into());
    }
    if lower.contains("no module named") && venv {
        return Some("That interpreter cannot see the workspace venv. Run `.venv/bin/python` instead of `python3`.".into());
    }
    if lower.contains("python: command not found") || lower.contains("python: not found") {
        return Some("Use `python3` or `.venv/bin/python`.".into());
    }
    if let Some(rest) = output.split("missing required argument `").nth(1) {
        let key = rest.split('`').next().unwrap_or("");
        if !key.is_empty() {
            return Some(format!("Send a JSON object that includes \"{key}\"."));
        }
    }
    if lower.contains("unknown tool") && !offered.is_empty() {
        return Some(format!("Use one of: {}.", offered.join(", ")));
    }
    None
}

fn fingerprint(name: &str, raw: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in name.bytes().chain(raw.bytes()) {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn native_assistant(content: &str, calls: &[ToolCall]) -> Value {
    json!({
        "role": "assistant",
        "content": content,
        "tool_calls": calls.iter().map(|call| json!({
            "id": call.id,
            "type": "function",
            "function": {"name": call.name, "arguments": call.arguments_raw}
        })).collect::<Vec<_>>()
    })
}

fn install_guidance(messages: &mut Vec<Value>, protocol: Protocol, schemas: &[Value], workspace: &Path, mode: super::ide_loop::IdeMode) {
    let mut guidance = match protocol {
        Protocol::Native => prompt::native_instructions().to_string(),
        Protocol::Assisted => prompt::assisted_instructions(schemas),
    };
    let map = super::repo_map::compact(workspace, 1800);
    if !map.is_empty() && !guidance.contains("REPO MAP:") {
        guidance.push_str("\n\nREPO MAP:\n");
        guidance.push_str(&map);
    }
    let mode_text = super::ide_loop::mode_instructions(mode);
    if !mode_text.is_empty() && !guidance.contains(mode_text.as_str()) {
        guidance.push_str("\n\n");
        guidance.push_str(&mode_text);
    }
    if let Some(first) = messages.first_mut()
        && first.get("role").and_then(|v| v.as_str()) == Some("system")
    {
        let existing = first.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if protocol == Protocol::Assisted && existing.contains(prompt::native_instructions()) {
            first["content"] = json!(existing.replace(prompt::native_instructions(), &guidance));
            return;
        }
        if protocol == Protocol::Assisted && existing.contains("TOOL PROTOCOL:") {
            return;
        }
        first["content"] = json!(format!("{existing}\n\n{guidance}"));
        return;
    }
    messages.insert(0, json!({"role":"system","content": guidance}));
}

async fn resolve_protocol(service: &ToolService, request: &AgentRequest, events: &mpsc::Sender<AgentEvent>) -> Result<Protocol, String> {
    match request.protocol {
        ProtocolChoice::Fixed(protocol) => Ok(protocol),
        ProtocolChoice::Auto => {
            if let Some(protocol) = service.book().resolve(&request.model) {
                return Ok(protocol);
            }
            let _ = events
                .send(AgentEvent::Status {
                    protocol: "probing".into(),
                    backend: request.backend_name.clone(),
                    model: request.model.clone(),
                })
                .await;
            let turn = infer::complete(
                service.http(),
                &request.kind,
                &request.model,
                &capability::probe_messages(),
                Some(&[capability::probe_tool()]),
                request.timeout,
                Some(0.0),
                Some(512),
                |_| {},
            )
            .await?;
            let native = turn.tool_calls.iter().any(|call| call.name == "capability_probe");
            let protocol = if native { Protocol::Native } else { Protocol::Assisted };
            if native || !turn.truncated {
                service.book().remember(&request.model, protocol, "probe");
                service.note_registry_capability(&request.model, native);
            }
            Ok(protocol)
        }
    }
}

fn openai_tool(tool: &crate::tools::registry::Tool) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.parameters,
        }
    })
}

/// Runs `work` until it finishes. If the client drops the event stream, the
/// work is cancelled so the upstream request and any sandboxed command stop.
async fn until_disconnect<T>(events: &mpsc::Sender<AgentEvent>, work: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::pin!(work);
    tokio::select! {
        biased;
        _ = events.closed() => None,
        result = work => Some(result),
    }
}

fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    format!("{}\n[truncated]", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use crate::tools::infer::InferKind;
    use crate::tools::service::ToolService;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn native_loop_writes_a_file_and_stops() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |body: axum::Json<serde_json::Value>| {
                let hits2 = Arc::clone(&hits2);
                async move {
                    let n = hits2.fetch_add(1, Ordering::SeqCst);
                    assert!(body["tools"].is_array(), "native mode sends tool schemas");
                    if n == 0 {
                        axum::Json(json!({
                            "choices": [{
                                "finish_reason": "tool_calls",
                                "message": {
                                    "role": "assistant",
                                    "content": "",
                                    "tool_calls": [{
                                        "id": "call_1",
                                        "type": "function",
                                        "function": {
                                            "name": "write_file",
                                            "arguments": "{\"path\":\"hello.txt\",\"content\":\"hello\"}"
                                        }
                                    }]
                                }
                            }]
                        }))
                    } else {
                        let roles: Vec<_> = body["messages"].as_array().unwrap().iter().filter_map(|m| m.get("role").and_then(|v| v.as_str())).collect();
                        assert!(roles.contains(&"tool"), "tool result is returned to the model: {roles:?}");
                        axum::Json(json!({
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {"role": "assistant", "content": "wrote hello.txt"}
                            }]
                        }))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let root = tempfile::tempdir().unwrap();
        let cfg = ToolsConfig {
            workspace: Some(root.path().display().to_string()),
            ..ToolsConfig::default()
        };
        let service = ToolService::bootstrap(&cfg, root.path()).await;
        let workspace = service.prepare_workspace(Some("job")).unwrap();
        let (tx, mut rx) = mpsc::channel(32);
        let request = AgentRequest {
            model: "mock".into(),
            kind: InferKind::OpenAi { base: format!("http://{addr}") },
            backend_name: "openai".into(),
            protocol: ProtocolChoice::Fixed(crate::tools::capability::Protocol::Native),
            messages: vec![json!({"role":"user","content":"create hello.txt"})],
            workspace,
            temperature: Some(0.0),
            max_tokens: Some(128),
            timeout: std::time::Duration::from_secs(10),
            need_artifact: false,
            approval: None,
            node_id: None,
            node_name: None,
            ide_mode: crate::tools::ide_loop::IdeMode::Legacy,
            max_steps: 0,
            diff_review: false,
        };
        run(&service, request, tx).await;
        let text = std::fs::read_to_string(root.path().join("job/hello.txt")).unwrap();
        assert_eq!(text, "hello");
        let mut saw_result = false;
        let mut summary = String::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                AgentEvent::ToolResult { ok, .. } => saw_result = ok,
                AgentEvent::Done { content, .. } => summary = content,
                _ => {}
            }
        }
        assert!(saw_result);
        assert_eq!(summary, "wrote hello.txt");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn assisted_json_writes_a_file_and_is_not_streamed_as_text() {
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|body: axum::Json<serde_json::Value>| async move {
                let turns = body["messages"].as_array().unwrap().len();
                if turns < 3 {
                    axum::Json(json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {
                                "role": "assistant",
                                "content": "{\"tool\":\"write_file\",\"arguments\":{\"path\":\"note.txt\",\"content\":\"ok\"}}"
                            }
                        }]
                    }))
                } else {
                    axum::Json(json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {"role": "assistant", "content": "{\"tool\":\"finish\",\"arguments\":{\"summary\":\"wrote note.txt\"}}"}
                        }]
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let root = tempfile::tempdir().unwrap();
        let cfg = ToolsConfig {
            workspace: Some(root.path().display().to_string()),
            ..ToolsConfig::default()
        };
        let service = ToolService::bootstrap(&cfg, root.path()).await;
        let workspace = service.prepare_workspace(Some("job")).unwrap();
        let (tx, mut rx) = mpsc::channel(32);
        let request = AgentRequest {
            model: "mock".into(),
            kind: InferKind::OpenAi { base: format!("http://{addr}") },
            backend_name: "openai".into(),
            protocol: ProtocolChoice::Fixed(crate::tools::capability::Protocol::Assisted),
            messages: vec![json!({"role":"user","content":"create note.txt"})],
            workspace,
            temperature: Some(0.0),
            max_tokens: Some(128),
            timeout: std::time::Duration::from_secs(10),
            need_artifact: false,
            approval: None,
            node_id: None,
            node_name: None,
            ide_mode: crate::tools::ide_loop::IdeMode::Legacy,
            max_steps: 0,
            diff_review: false,
        };
        run(&service, request, tx).await;
        let text = std::fs::read_to_string(root.path().join("job/note.txt")).unwrap();
        assert_eq!(text, "ok");
        let mut saw_json = false;
        let mut summary = String::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                AgentEvent::Text { delta } if delta.contains("write_file") => saw_json = true,
                AgentEvent::Done { content, .. } => summary = content,
                _ => {}
            }
        }
        assert!(!saw_json, "tool JSON must not be shown as chat text");
        assert_eq!(summary, "wrote note.txt");
    }

    #[tokio::test]
    async fn dropping_the_client_cancels_the_in_flight_turn() {
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|| async {
                std::future::pending::<()>().await;
                axum::Json(json!({}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let root = tempfile::tempdir().unwrap();
        let cfg = ToolsConfig {
            workspace: Some(root.path().display().to_string()),
            ..ToolsConfig::default()
        };
        let service = ToolService::bootstrap(&cfg, root.path()).await;
        let workspace = service.prepare_workspace(Some("job")).unwrap();
        let (tx, rx) = mpsc::channel(4);
        let request = AgentRequest {
            model: "mock".into(),
            kind: InferKind::OpenAi { base: format!("http://{addr}") },
            backend_name: "openai".into(),
            protocol: ProtocolChoice::Fixed(crate::tools::capability::Protocol::Native),
            messages: vec![json!({"role":"user","content":"keep going"})],
            workspace,
            temperature: Some(0.0),
            max_tokens: Some(32),
            timeout: std::time::Duration::from_secs(30),
            need_artifact: false,
            approval: None,
            node_id: None,
            node_name: None,
            ide_mode: crate::tools::ide_loop::IdeMode::Legacy,
            max_steps: 0,
            diff_review: false,
        };
        let task = tokio::spawn(async move { run(&service, request, tx).await });
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(2), task).await.expect("loop stopped after the client left").unwrap();
    }

    #[test]
    fn finish_rejects_a_missing_path_and_a_command_that_never_ran() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "hello").unwrap();
        assert!(finish_problem("wrote hello.txt", dir.path(), &[]).is_none());
        assert!(finish_problem("verified qrgen/out.png exists", dir.path(), &[]).is_some());
        assert!(finish_problem("ran the tests successfully", dir.path(), &[]).is_some());
        let outcomes = vec![Outcome { name: "run_command".into(), ok: true, output: String::new() }];
        assert!(finish_problem("ran the tests successfully", dir.path(), &outcomes).is_none());
        assert!(finish_problem("qrgen/out.png was not created", dir.path(), &[]).is_none());
    }

    #[test]
    fn a_verified_qr_ends_a_qr_request_instead_of_a_later_edit() {
        let messages = vec![json!({"role":"user","content":"can you make a qr code"})];
        let outcomes = vec![Outcome {
            name: "qr_generate".into(),
            ok: true,
            output: "wrote qr-abc.png\nverified png 256x256".into(),
        }];
        let done = finish_if_qr_ready(&outcomes, &messages).unwrap();
        assert!(done.contains("qr-abc.png"));
        assert!(finish_if_qr_ready(&outcomes, &[json!({"role":"user","content":"implement a qr function"})]).is_none());
        assert!(qr_is_the_task(&messages));
    }

    #[test]
    fn a_successful_call_does_not_count_as_a_repeat() {
        let mut failures = Failures::default();
        let call = ToolCall::new("1", "run_command", json!({"command": "pip install qrcode"}));
        assert!(failures.block(std::slice::from_ref(&call), 3).is_none());
        assert_eq!(failures.observe(&call, true), 0);
        assert_eq!(failures.observe(&call, true), 0);
        assert!(failures.block(std::slice::from_ref(&call), 3).is_none());
        failures.observe(&call, false);
        failures.observe(&call, false);
        failures.observe(&call, false);
        assert!(failures.block(std::slice::from_ref(&call), 3).is_some());
        let hint = corrective_hint("error: externally-managed-environment", &["run_command".into()], false).unwrap();
        assert!(hint.contains(".venv/bin/pip"));
    }

    #[tokio::test]
    async fn finish_that_invents_a_file_is_sent_back() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |_body: axum::Json<serde_json::Value>| {
                let hits2 = Arc::clone(&hits2);
                async move {
                    let n = hits2.fetch_add(1, Ordering::SeqCst);
                    let content = match n {
                        0 => r#"{"tool":"write_file","arguments":{"path":"hello.txt","content":"hello"}}"#,
                        1 => r#"{"tool":"finish","arguments":{"summary":"verified qrgen/out.png exists"}}"#,
                        _ => r#"{"tool":"finish","arguments":{"summary":"wrote hello.txt"}}"#,
                    };
                    axum::Json(json!({"choices":[{"message":{"role":"assistant","content": content}}]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        let cfg = ToolsConfig {
            workspace: Some(root.path().display().to_string()),
            ..ToolsConfig::default()
        };
        let service = ToolService::bootstrap(&cfg, root.path()).await;
        let workspace = service.prepare_workspace(Some("job")).unwrap();
        let (tx, mut rx) = mpsc::channel(32);
        let request = AgentRequest {
            model: "mock".into(),
            kind: InferKind::OpenAi { base: format!("http://{addr}") },
            backend_name: "openai".into(),
            protocol: ProtocolChoice::Fixed(crate::tools::capability::Protocol::Assisted),
            messages: vec![json!({"role":"user","content":"create hello.txt"})],
            workspace,
            temperature: Some(0.0),
            max_tokens: Some(128),
            timeout: std::time::Duration::from_secs(10),
            need_artifact: false,
            approval: None,
            node_id: None,
            node_name: None,
            ide_mode: crate::tools::ide_loop::IdeMode::Legacy,
            max_steps: 0,
            diff_review: false,
        };
        run(&service, request, tx).await;
        assert_eq!(std::fs::read_to_string(root.path().join("job/hello.txt")).unwrap(), "hello");
        let mut summary = String::new();
        let mut saw_missing = false;
        while let Ok(event) = rx.try_recv() {
            match event {
                AgentEvent::Error { message } if message.contains("qrgen/out.png") => saw_missing = true,
                AgentEvent::Done { content, .. } => summary = content,
                _ => {}
            }
        }
        assert!(saw_missing);
        assert_eq!(summary, "wrote hello.txt");
        assert!(hits.load(Ordering::SeqCst) >= 3);
    }

    #[tokio::test]
    async fn agent_calls_an_mcp_echo_tool() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_echo.py");
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|body: axum::Json<serde_json::Value>| async move {
                let echoed = body["messages"].as_array().unwrap().iter().any(|message| {
                    message.get("content").and_then(|v| v.as_str()).unwrap_or("").contains("echo:pong")
                });
                let content = if echoed {
                    r#"{"tool":"finish","arguments":{"summary":"echoed pong"}}"#
                } else {
                    r#"{"tool":"mcp_echo_echo","arguments":{"text":"pong"}}"#
                };
                axum::Json(json!({"choices":[{"message":{"role":"assistant","content": content}}]}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        let cfg = ToolsConfig {
            workspace: Some(root.path().display().to_string()),
            mcp: vec![crate::config::McpServerConfig {
                name: "echo".into(),
                transport: "stdio".into(),
                command: Some("python3".into()),
                args: vec![script.display().to_string()],
                url: None,
                env: Default::default(),
                ..Default::default()
            }],
            ..ToolsConfig::default()
        };
        let service = ToolService::bootstrap(&cfg, root.path()).await;
        assert!(service.agent_definitions().iter().any(|tool| tool.name == "mcp_echo_echo"));
        let workspace = service.prepare_workspace(Some("job")).unwrap();
        let (tx, mut rx) = mpsc::channel(32);
        let request = AgentRequest {
            model: "mock".into(),
            kind: InferKind::OpenAi { base: format!("http://{addr}") },
            backend_name: "openai".into(),
            protocol: ProtocolChoice::Fixed(crate::tools::capability::Protocol::Assisted),
            messages: vec![json!({"role":"user","content":"echo pong"})],
            workspace,
            temperature: Some(0.0),
            max_tokens: Some(64),
            timeout: std::time::Duration::from_secs(10),
            need_artifact: false,
            approval: None,
            node_id: None,
            node_name: None,
            ide_mode: crate::tools::ide_loop::IdeMode::Legacy,
            max_steps: 0,
            diff_review: false,
        };
        run(&service, request, tx).await;
        let mut saw = false;
        let mut summary = String::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                AgentEvent::ToolResult { name, ok, output, .. } if name == "mcp_echo_echo" => {
                    saw = ok && output.contains("echo:pong");
                }
                AgentEvent::Done { content, .. } => summary = content,
                _ => {}
            }
        }
        assert!(saw, "mcp echo result was not returned");
        assert_eq!(summary, "echoed pong");
    }

    #[tokio::test]
    async fn approval_gate_blocks_denied_write_and_allows_approved_write() {
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|body: axum::Json<serde_json::Value>| async move {
                let msgs = body["messages"].as_array().unwrap();
                let saw_tool = msgs.iter().any(|m| m.get("role").and_then(|v| v.as_str()) == Some("tool"));
                if !saw_tool {
                    axum::Json(json!({
                        "choices": [{
                            "finish_reason": "tool_calls",
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_w",
                                    "type": "function",
                                    "function": {
                                        "name": "write_file",
                                        "arguments": "{\"path\":\"guarded.txt\",\"content\":\"secret\"}"
                                    }
                                }]
                            }
                        }]
                    }))
                } else {
                    axum::Json(json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {"role": "assistant", "content": "done"}
                        }]
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let root = tempfile::tempdir().unwrap();
        let cfg = ToolsConfig {
            workspace: Some(root.path().display().to_string()),
            ..ToolsConfig::default()
        };
        let service = Arc::new(ToolService::bootstrap(&cfg, root.path()).await);
        let workspace = service.prepare_workspace(Some("job")).unwrap();
        let gate = Arc::new(ToolApprovalGate::new());

        // 1) Deny path
        let (tx, mut rx) = mpsc::channel(32);
        let req_deny = AgentRequest {
            model: "mock".into(),
            kind: InferKind::OpenAi { base: format!("http://{addr}") },
            backend_name: "openai".into(),
            protocol: ProtocolChoice::Fixed(crate::tools::capability::Protocol::Native),
            messages: vec![json!({"role":"user","content":"write guarded.txt"})],
            workspace: workspace.clone(),
            temperature: Some(0.0),
            max_tokens: Some(64),
            timeout: Duration::from_secs(10),
            need_artifact: false,
            approval: Some(ApprovalContext {
                gate: Arc::clone(&gate),
                session_id: "sess-a".into(),
                execution_id: "exec-deny".into(),
                timeout: Duration::from_secs(5),
            }),
            node_id: Some("node-1".into()),
            node_name: Some("alpha".into()),
            ide_mode: crate::tools::ide_loop::IdeMode::Legacy,
            max_steps: 0,
            diff_review: false,
        };
        let service_c = Arc::clone(&service);
        let task = tokio::spawn(async move { run(service_c.as_ref(), req_deny, tx).await });
        while let Some(ev) = rx.recv().await {
            if let AgentEvent::ToolApprovalRequired { approval_id, session_id, .. } = ev {
                gate.resolve(&approval_id, &session_id, false).unwrap();
            }
        }
        task.await.unwrap();
        assert!(!root.path().join("job/guarded.txt").exists());

        // 2) Approve path
        let (tx2, mut rx2) = mpsc::channel(32);
        let req_allow = AgentRequest {
            model: "mock".into(),
            kind: InferKind::OpenAi { base: format!("http://{addr}") },
            backend_name: "openai".into(),
            protocol: ProtocolChoice::Fixed(crate::tools::capability::Protocol::Native),
            messages: vec![json!({"role":"user","content":"write guarded.txt"})],
            workspace,
            temperature: Some(0.0),
            max_tokens: Some(64),
            timeout: Duration::from_secs(10),
            need_artifact: false,
            approval: Some(ApprovalContext {
                gate: Arc::clone(&gate),
                session_id: "sess-a".into(),
                execution_id: "exec-allow".into(),
                timeout: Duration::from_secs(5),
            }),
            node_id: Some("node-1".into()),
            node_name: Some("alpha".into()),
            ide_mode: crate::tools::ide_loop::IdeMode::Legacy,
            max_steps: 0,
            diff_review: false,
        };
        let service_c2 = Arc::clone(&service);
        let task2 = tokio::spawn(async move { run(service_c2.as_ref(), req_allow, tx2).await });
        let mut saw_telemetry = false;
        while let Some(ev) = rx2.recv().await {
            match ev {
                AgentEvent::ToolApprovalRequired { approval_id, session_id, .. } => {
                    gate.resolve(&approval_id, &session_id, true).unwrap();
                }
                AgentEvent::Telemetry { final_sample: true, node_name, .. } => {
                    saw_telemetry = node_name.as_deref() == Some("alpha");
                }
                _ => {}
            }
        }
        task2.await.unwrap();
        assert_eq!(std::fs::read_to_string(root.path().join("job/guarded.txt")).unwrap(), "secret");
        assert!(saw_telemetry);
    }

    #[tokio::test]
    async fn native_plain_text_greeting_completes_without_nudge_or_downgrade() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |_body: axum::Json<serde_json::Value>| {
                let hits2 = Arc::clone(&hits2);
                async move {
                    hits2.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {
                                "role": "assistant",
                                "content": "Hello! How can I help you?"
                            }
                        }]
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let root = tempfile::tempdir().unwrap();
        let cfg = ToolsConfig {
            workspace: Some(root.path().display().to_string()),
            ..ToolsConfig::default()
        };
        let service = ToolService::bootstrap(&cfg, root.path()).await;
        service.book().remember("cached-native-model", crate::tools::capability::Protocol::Native, "probe");
        let workspace = service.prepare_workspace(Some("job")).unwrap();

        for protocol_choice in [
            ProtocolChoice::Fixed(crate::tools::capability::Protocol::Native),
            ProtocolChoice::Auto,
        ] {
            hits.store(0, Ordering::SeqCst);
            let (tx, mut rx) = mpsc::channel(32);
            let request = AgentRequest {
                model: "cached-native-model".into(),
                kind: InferKind::OpenAi { base: format!("http://{addr}") },
                backend_name: "openai".into(),
                protocol: protocol_choice,
                messages: vec![json!({"role":"user","content":"hi"})],
                workspace: workspace.clone(),
                temperature: Some(0.0),
                max_tokens: Some(128),
                timeout: std::time::Duration::from_secs(10),
                need_artifact: false,
                approval: None,
                node_id: None,
                node_name: None,
                ide_mode: crate::tools::ide_loop::IdeMode::Legacy,
                max_steps: 0,
                diff_review: false,
            };
            run(&service, request, tx).await;
            let mut saw_error = false;
            let mut done_content = String::new();
            let mut done_protocol = String::new();
            while let Ok(event) = rx.try_recv() {
                match event {
                    AgentEvent::Error { .. } => saw_error = true,
                    AgentEvent::Done { content, protocol, .. } => {
                        done_content = content;
                        done_protocol = protocol;
                    }
                    _ => {}
                }
            }
            assert!(!saw_error, "greeting must not emit AgentEvent::Error");
            assert_eq!(hits.load(Ordering::SeqCst), 1, "should complete in 1 turn");
            assert_eq!(done_protocol, "native");
            assert_eq!(done_content, "Hello! How can I help you?");
        }
    }

    #[tokio::test]
    async fn assisted_plain_text_greeting_completes_without_nudge() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |_body: axum::Json<serde_json::Value>| {
                let hits2 = Arc::clone(&hits2);
                async move {
                    hits2.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {
                                "role": "assistant",
                                "content": "Hello! How can I help you?"
                            }
                        }]
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let root = tempfile::tempdir().unwrap();
        let cfg = ToolsConfig {
            workspace: Some(root.path().display().to_string()),
            ..ToolsConfig::default()
        };
        let service = ToolService::bootstrap(&cfg, root.path()).await;
        let workspace = service.prepare_workspace(Some("job")).unwrap();
        let (tx, mut rx) = mpsc::channel(32);
        let request = AgentRequest {
            model: "mock".into(),
            kind: InferKind::OpenAi { base: format!("http://{addr}") },
            backend_name: "openai".into(),
            protocol: ProtocolChoice::Fixed(crate::tools::capability::Protocol::Assisted),
            messages: vec![json!({"role":"user","content":"hi"})],
            workspace,
            temperature: Some(0.0),
            max_tokens: Some(128),
            timeout: std::time::Duration::from_secs(10),
            need_artifact: false,
            approval: None,
            node_id: None,
            node_name: None,
            ide_mode: crate::tools::ide_loop::IdeMode::Legacy,
            max_steps: 0,
            diff_review: false,
        };
        run(&service, request, tx).await;
        let mut saw_error = false;
        let mut done_content = String::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                AgentEvent::Error { .. } => saw_error = true,
                AgentEvent::Done { content, .. } => done_content = content,
                _ => {}
            }
        }
        assert!(!saw_error, "greeting must not emit AgentEvent::Error");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "should complete in 1 turn");
        assert_eq!(done_content, "Hello! How can I help you?");
    }

    #[tokio::test]
    async fn assisted_retries_broken_tool_call_then_executes() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |_body: axum::Json<serde_json::Value>| {
                let hits2 = Arc::clone(&hits2);
                async move {
                    let n = hits2.fetch_add(1, Ordering::SeqCst);
                    let content = match n {
                        0 => "<tool_call>{\"tool\":\"list_dir\",\"arguments\":{",
                        1 => "{\"tool\":\"list_dir\",\"arguments\":{\"path\":\".\"}}",
                        _ => "The workspace contains sample.txt.",
                    };
                    axum::Json(json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {
                                "role": "assistant",
                                "content": content
                            }
                        }]
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let root = tempfile::tempdir().unwrap();
        let cfg = ToolsConfig {
            workspace: Some(root.path().display().to_string()),
            ..ToolsConfig::default()
        };
        let service = ToolService::bootstrap(&cfg, root.path()).await;
        let workspace = service.prepare_workspace(Some("job")).unwrap();
        std::fs::write(workspace.join("sample.txt"), "hello").unwrap();
        let (tx, mut rx) = mpsc::channel(32);
        let request = AgentRequest {
            model: "mock".into(),
            kind: InferKind::OpenAi { base: format!("http://{addr}") },
            backend_name: "openai".into(),
            protocol: ProtocolChoice::Fixed(crate::tools::capability::Protocol::Assisted),
            messages: vec![json!({"role":"user","content":"list files"})],
            workspace,
            temperature: Some(0.0),
            max_tokens: Some(128),
            timeout: std::time::Duration::from_secs(10),
            need_artifact: false,
            approval: None,
            node_id: None,
            node_name: None,
            ide_mode: crate::tools::ide_loop::IdeMode::Legacy,
            max_steps: 0,
            diff_review: false,
        };
        run(&service, request, tx).await;
        let mut list_dir_ok = false;
        let mut done_content = String::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                AgentEvent::ToolResult { name, ok, output, .. } if name == "list_dir" => {
                    list_dir_ok = ok && output.contains("sample.txt");
                }
                AgentEvent::Done { content, .. } => done_content = content,
                _ => {}
            }
        }
        assert!(list_dir_ok, "list_dir should succeed after retry");
        assert_eq!(done_content, "The workspace contains sample.txt.");
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn need_artifact_retries_and_errors_when_model_refuses_tools() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |_body: axum::Json<serde_json::Value>| {
                let hits2 = Arc::clone(&hits2);
                async move {
                    hits2.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {
                                "role": "assistant",
                                "content": "I cannot do that right now."
                            }
                        }]
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let root = tempfile::tempdir().unwrap();
        let cfg = ToolsConfig {
            workspace: Some(root.path().display().to_string()),
            max_format_retries: 2,
            ..ToolsConfig::default()
        };
        let service = ToolService::bootstrap(&cfg, root.path()).await;
        let workspace = service.prepare_workspace(Some("job")).unwrap();
        let (tx, mut rx) = mpsc::channel(32);
        let request = AgentRequest {
            model: "mock".into(),
            kind: InferKind::OpenAi { base: format!("http://{addr}") },
            backend_name: "openai".into(),
            protocol: ProtocolChoice::Fixed(crate::tools::capability::Protocol::Assisted),
            messages: vec![json!({"role":"user","content":"create artifact.txt"})],
            workspace,
            temperature: Some(0.0),
            max_tokens: Some(128),
            timeout: std::time::Duration::from_secs(10),
            need_artifact: true,
            approval: None,
            node_id: None,
            node_name: None,
            ide_mode: crate::tools::ide_loop::IdeMode::Legacy,
            max_steps: 0,
            diff_review: false,
        };
        run(&service, request, tx).await;
        let mut errors = Vec::new();
        let mut done_content = String::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                AgentEvent::Error { message } => errors.push(message),
                AgentEvent::Done { content, .. } => done_content = content,
                _ => {}
            }
        }
        assert_eq!(hits.load(Ordering::SeqCst), 3, "initial attempt + 2 retries");
        assert_eq!(done_content, "task requires a tool artifact but the model would not call a tool");
        assert!(errors.iter().any(|e| e == "task requires a tool artifact but the model would not call a tool"));
    }
}
