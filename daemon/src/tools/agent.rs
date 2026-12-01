//! Multi-turn tool loop.
//!
//! Native mode sends the server's tool schema and reads structured tool
//! calls, assembling them from stream fragments. Assisted mode is for models
//! with no tool API: the prompt requires one JSON object, the reply is
//! validated, and a bad reply is sent back for another try. Either mode
//! executes the call and returns the result to the same model.

use super::capability::{self, Protocol};
use super::extract::extract_call;
use super::format::{ToolCall, ToolResult};
use super::infer::{self, InferKind, ModelTurn};
use super::prompt::{self, NUDGE};
use super::service::ToolService;
use crate::agents::AgentOrchestrator;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Clone, Debug)]
pub enum ProtocolChoice {
    Auto,
    Fixed(Protocol),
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
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    Status { protocol: String, backend: String, model: String },
    Text { delta: String },
    ToolCallDelta { index: usize, id: String, name: String, arguments_delta: String },
    ToolRequest { id: String, name: String, arguments: Value, status: String },
    ToolResult { id: String, name: String, ok: bool, output: String },
    Error { message: String },
    Done { content: String, turns: usize, protocol: String },
}

pub async fn run(service: &ToolService, request: AgentRequest, events: mpsc::Sender<AgentEvent>) {
    let protocol = match resolve_protocol(service, &request, &events).await {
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

    let definitions = service.agent_definitions();
    let schemas: Vec<Value> = definitions.iter().map(openai_tool).collect();
    let mut messages = request.messages.clone();
    install_guidance(&mut messages, protocol, &schemas);

    let policy = service.policy_for(&request.workspace);
    let limits = service.limits();
    let orchestrator = AgentOrchestrator::new(limits.max_turns);
    let mut turn = 0usize;
    let mut tool_calls_used = 0usize;
    let mut bad_format = 0usize;
    let mut repeat: Option<(u64, usize)> = None;
    let mut final_text = String::new();

    loop {
        if events.is_closed() {
            return;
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
        let mut streamed_text = false;
        let completed = infer::complete(
            service.http(),
            &request.kind,
            &request.model,
            &messages,
            tools,
            request.timeout,
            request.temperature,
            request.max_tokens.or(Some(limits.max_output_tokens)),
            |delta| {
                if !delta.text.is_empty() {
                    streamed_text = true;
                    let _ = events.try_send(AgentEvent::Text { delta: delta.text });
                }
                if delta.tool_index.is_some() && !delta.arguments_delta.is_empty() {
                    let _ = events.try_send(AgentEvent::ToolCallDelta {
                        index: delta.tool_index.unwrap_or(0),
                        id: delta.tool_id,
                        name: delta.tool_name,
                        arguments_delta: delta.arguments_delta,
                    });
                }
            },
        )
        .await;

        let model_turn = match completed {
            Ok(turn) => turn,
            Err(message) => {
                let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
                final_text = message;
                break;
            }
        };
        // A non-streaming upstream emits text through the delta callback already.
        // If nothing was streamed, surface the full content once.
        if !streamed_text && !model_turn.content.is_empty() {
            let _ = events.send(AgentEvent::Text { delta: model_turn.content.clone() }).await;
        }
        turn += 1;

        match protocol {
            Protocol::Native => match native_step(&model_turn, turn) {
                NativeStep::Answer(text) => {
                    final_text = text;
                    break;
                }
                NativeStep::Calls { structured, calls } => {
                    if tool_calls_used + calls.len() > limits.max_tool_calls {
                        let message = format!("stopped: tool call limit {} reached", limits.max_tool_calls);
                        let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
                        final_text = message;
                        break;
                    }
                    if let Some(message) = repeat_guard(&calls, &mut repeat, limits.max_identical) {
                        let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
                        final_text = message;
                        break;
                    }
                    tool_calls_used += calls.len();
                    if structured {
                        messages.push(native_assistant(&model_turn.content, &calls));
                    } else {
                        messages.push(json!({"role":"assistant","content": model_turn.content}));
                    }
                    let mut finished = false;
                    for call in &calls {
                        if call.name == "finish" {
                            final_text = call.arguments.get("summary").and_then(|v| v.as_str()).unwrap_or("finished").to_string();
                            let _ = events.send(done_request(call)).await;
                            finished = true;
                            break;
                        }
                        let result = execute_one(service, &policy, call, &events).await;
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
                    if finished {
                        break;
                    }
                }
            },
            Protocol::Assisted => {
                let extracted = extract_call(&model_turn.content, &format!("call_{turn}"));
                match extracted {
                    Some(call) if call.name == "finish" => {
                        final_text = call
                            .arguments
                            .get("summary")
                            .and_then(|v| v.as_str())
                            .unwrap_or("finished")
                            .to_string();
                        break;
                    }
                    Some(call) => {
                        bad_format = 0;
                        if tool_calls_used + 1 > limits.max_tool_calls {
                            let message = format!("stopped: tool call limit {} reached", limits.max_tool_calls);
                            let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
                            final_text = message;
                            break;
                        }
                        if let Some(message) = repeat_guard(std::slice::from_ref(&call), &mut repeat, limits.max_identical) {
                            let _ = events.send(AgentEvent::Error { message: message.clone() }).await;
                            final_text = message;
                            break;
                        }
                        tool_calls_used += 1;
                        messages.push(json!({"role":"assistant","content": model_turn.content}));
                        let result = execute_one(service, &policy, &call, &events).await;
                        messages.push(prompt::tool_result_message(&result.name, &result.output, result.ok));
                    }
                    None => {
                        bad_format += 1;
                        if bad_format > limits.max_format_retries || model_turn.truncated {
                            final_text = if model_turn.content.trim().is_empty() {
                                "model stopped without a tool call".into()
                            } else {
                                model_turn.content.clone()
                            };
                            break;
                        }
                        messages.push(json!({"role":"assistant","content": model_turn.content}));
                        messages.push(json!({"role":"user","content": NUDGE}));
                        let _ = events
                            .send(AgentEvent::Error { message: "reply was not a tool call; asking the model to retry".into() })
                            .await;
                    }
                }
            }
        }
    }

    let _ = events
        .send(AgentEvent::Done { content: final_text, turns: turn, protocol: protocol.as_str().into() })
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
    if let Some(call) = extract_call(&turn.content, &format!("call_{n}")) {
        if call.name != "finish" || call.arguments.get("summary").is_some() {
            // A bare finish is an answer. Any other recovered call is executed.
            if call.name == "finish" {
                let summary = call.arguments.get("summary").and_then(|v| v.as_str()).unwrap_or("").to_string();
                return NativeStep::Answer(if summary.is_empty() { turn.content.clone() } else { summary });
            }
            return NativeStep::Calls { structured: false, calls: vec![call] };
        }
    }
    NativeStep::Answer(turn.content.clone())
}

fn done_request(call: &ToolCall) -> AgentEvent {
    AgentEvent::ToolRequest {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments: call.arguments.clone(),
        status: "finished".into(),
    }
}

async fn execute_one(service: &ToolService, policy: &super::sandbox::SandboxPolicy, call: &ToolCall, events: &mpsc::Sender<AgentEvent>) -> ToolResult {
    let _ = events
        .send(AgentEvent::ToolRequest {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: if call.arguments.is_null() { json!({}) } else { call.arguments.clone() },
            status: "running".into(),
        })
        .await;
    let result = if let Some(error) = &call.parse_error {
        ToolResult {
            id: call.id.clone(),
            name: call.name.clone(),
            ok: false,
            output: format!("{error}. Raw arguments: {}", clip(&call.arguments_raw, 400)),
        }
    } else if call.name.is_empty() {
        ToolResult { id: call.id.clone(), name: call.name.clone(), ok: false, output: "tool call has no name".into() }
    } else {
        service.execute(policy, call).await
    };
    let _ = events
        .send(AgentEvent::ToolResult {
            id: result.id.clone(),
            name: result.name.clone(),
            ok: result.ok,
            output: clip(&result.output, 4000),
        })
        .await;
    result
}

fn repeat_guard(calls: &[ToolCall], repeat: &mut Option<(u64, usize)>, max_identical: usize) -> Option<String> {
    for call in calls {
        let fingerprint = fingerprint(&call.name, &call.arguments_raw);
        let streak = match *repeat {
            Some((prev, n)) if prev == fingerprint => n + 1,
            _ => 1,
        };
        *repeat = Some((fingerprint, streak));
        if streak >= max_identical {
            return Some(format!(
                "stopped: `{0}` was called with the same arguments {1} times",
                call.name, streak
            ));
        }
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

fn install_guidance(messages: &mut Vec<Value>, protocol: Protocol, schemas: &[Value]) {
    let guidance = match protocol {
        Protocol::Native => prompt::native_instructions().to_string(),
        Protocol::Assisted => prompt::assisted_instructions(schemas),
    };
    if let Some(first) = messages.first_mut() {
        if first.get("role").and_then(|v| v.as_str()) == Some("system") {
            let existing = first.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string();
            first["content"] = json!(format!("{existing}\n\n{guidance}"));
            return;
        }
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
                Some(128),
                |_| {},
            )
            .await?;
            let native = turn.tool_calls.iter().any(|call| call.name == "capability_probe");
            let protocol = if native { Protocol::Native } else { Protocol::Assisted };
            service.book().remember(&request.model, protocol, "probe");
            service.note_registry_capability(&request.model, native);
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
        let mut cfg = ToolsConfig::default();
        cfg.workspace = Some(root.path().display().to_string());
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
}
