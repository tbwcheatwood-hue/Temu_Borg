//! OpenAI-compatible tool harness for clients that execute tools themselves.
//!
//! Cline, Continue, and other editors send `tools` on `/v1/chat/completions`
//! and expect `tool_calls` back. They run those tools. This module does not.
//! A model that only prints a JSON call is translated into `tool_calls` so the
//! client can run it. A call that is already in the message history is not
//! emitted again.

use super::capability::Protocol;
use super::extract::{self, prose_outside_objects};
use super::format::ToolCall;
use super::infer::{self, InferKind, ModelTurn};
use super::prompt::{self, NUDGE};
use crate::data::agent::Resolved;
use crate::data::gateway::GatewayState;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Mode {
    Auto,
    Native,
    Assisted,
}

#[derive(Clone, Debug)]
pub struct ClientCompletion {
    pub content: String,
    pub calls: Vec<ToolCall>,
}

/// Client-supplied tool definitions. Empty, or `tool_choice: none`, means the
/// caller is not asking for a tool turn.
pub fn client_tool_list(body: &Value) -> Option<Vec<Value>> {
    if tool_choice_is_none(body) {
        return None;
    }
    let tools = body.get("tools")?.as_array()?;
    if tools.is_empty() {
        return None;
    }
    Some(tools.clone())
}

fn tool_choice_is_none(body: &Value) -> bool {
    match body.get("tool_choice") {
        Some(Value::String(text)) => text == "none",
        _ => false,
    }
}

/// Translate one client turn. `messages` may already contain tool results
/// from the client; those are context, not calls to run again.
pub async fn translate(
    client: &reqwest::Client,
    kind: &InferKind,
    model: &str,
    messages: Vec<Value>,
    tools: &[Value],
    mode: &str,
    timeout: Duration,
    temperature: Option<f64>,
    max_tokens: Option<u64>,
    max_format_retries: usize,
) -> Result<(ClientCompletion, Protocol), String> {
    let allowed = tool_names(tools);
    let mut mode = parse_mode(mode);
    let mut history = messages;
    let mut retries = 0usize;
    loop {
        let assisted = mode == Mode::Assisted;
        let used = if assisted { Protocol::Assisted } else { Protocol::Native };
        let mut outbound = if assisted {
            assisted_history(&history)
        } else {
            history.clone()
        };
        if assisted {
            append_guidance(&mut outbound, &prompt::assisted_instructions(tools));
        }
        let schema = if assisted { None } else { Some(tools) };
        let turn = match infer::complete(
            client,
            kind,
            model,
            &outbound,
            schema,
            timeout,
            temperature,
            max_tokens,
            |_| {},
        )
        .await
        {
            Ok(turn) => turn,
            Err(error) if !assisted && tools_rejected(&error) && mode != Mode::Native => {
                mode = Mode::Assisted;
                continue;
            }
            Err(error) => return Err(error),
        };
        let projected = project_turn(&turn, &allowed);
        if !projected.calls.is_empty() {
            let protocol = if turn.tool_calls.iter().any(|call| allowed.contains(&call.name)) {
                Protocol::Native
            } else {
                Protocol::Assisted
            };
            return Ok((
                ClientCompletion { content: String::new(), calls: projected.calls },
                protocol,
            ));
        }
        let invented = invented_names(&turn, &allowed);
        let broken = looks_like_broken_call(&turn.content) || !invented.is_empty();
        if broken && retries < max_format_retries && mode != Mode::Native {
            retries += 1;
            mode = Mode::Assisted;
            let nudge = if invented.is_empty() {
                NUDGE.to_string()
            } else {
                let names: Vec<&str> = allowed.iter().map(String::as_str).collect();
                format!(
                    "`{}` is not a tool you can call. Use one of: {}. Reply with one JSON object and no other text.",
                    invented.join(", "),
                    names.join(", ")
                )
            };
            history.push(json!({"role": "assistant", "content": turn.content}));
            history.push(json!({"role": "user", "content": nudge}));
            continue;
        }
        return Ok((
            ClientCompletion { content: turn.content, calls: Vec::new() },
            used,
        ));
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Projected {
    calls: Vec<ToolCall>,
}

/// Structured `tool_calls` win. Text is used only when it names a tool the
/// client actually advertised, and only when the reply is the call rather
/// than a long answer that mentions one.
pub(crate) fn project_turn(turn: &ModelTurn, allowed: &HashSet<String>) -> Projected {
    let structured: Vec<ToolCall> = turn
        .tool_calls
        .iter()
        .filter(|call| allowed.contains(&call.name) && call.parse_error.is_none())
        .cloned()
        .collect();
    if !structured.is_empty() {
        return Projected { calls: dedup(structured) };
    }
    let from_text = extract::extract_calls(&turn.content, "call");
    let matched: Vec<ToolCall> = from_text
        .into_iter()
        .filter(|call| allowed.contains(&call.name) && call.parse_error.is_none())
        .collect();
    if matched.is_empty() {
        return Projected { calls: Vec::new() };
    }
    let explicit = turn.content.contains("```")
        || turn.content.to_ascii_lowercase().contains("<tool_call")
        || turn.content.to_ascii_lowercase().contains("[tool_call]");
    if explicit || prose_outside_objects(&turn.content) < 400 {
        Projected { calls: dedup(matched) }
    } else {
        Projected { calls: Vec::new() }
    }
}

fn dedup(calls: Vec<ToolCall>) -> Vec<ToolCall> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for call in calls {
        let key = format!("{}\n{}", call.name, call.arguments_raw);
        if seen.insert(key) {
            out.push(call);
        }
    }
    out
}

fn looks_like_broken_call(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains('{')
        && (lower.contains("\"tool\"")
            || lower.contains("\"name\"")
            || lower.contains("\"arguments\"")
            || lower.contains("\"function\""))
}

fn invented_names(turn: &ModelTurn, allowed: &HashSet<String>) -> Vec<String> {
    let mut names = Vec::new();
    for call in turn.tool_calls.iter().chain(extract::extract_calls(&turn.content, "call").iter()) {
        if call.name.is_empty() || call.name == "finish" || allowed.contains(&call.name) {
            continue;
        }
        if !names.iter().any(|seen| seen == &call.name) {
            names.push(call.name.clone());
        }
    }
    names
}

fn tools_rejected(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("tool")
        && (lower.contains("support")
            || lower.contains("schema")
            || lower.contains("invalid")
            || lower.contains("unknown field")
            || lower.contains("unrecognized")
            || lower.contains("not permitted"))
}

fn parse_mode(text: &str) -> Mode {
    match text.trim().to_ascii_lowercase().as_str() {
        "native" => Mode::Native,
        "assisted" | "text" => Mode::Assisted,
        _ => Mode::Auto,
    }
}

pub fn tool_names(tools: &[Value]) -> HashSet<String> {
    tools
        .iter()
        .filter_map(|tool| {
            tool.pointer("/function/name")
                .and_then(|v| v.as_str())
                .or_else(|| tool.get("name").and_then(|v| v.as_str()))
                .map(str::to_string)
        })
        .collect()
}

fn assisted_history(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            let role = message.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            if role == "tool" {
                return json!({
                    "role": "user",
                    "content": format!(
                        "[TOOL RESULT]\n{}\nContinue with one JSON tool call, or answer normally if you are done.",
                        message_text(message)
                    )
                });
            }
            if role == "assistant" {
                if let Some(calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
                    if !calls.is_empty() {
                        let rendered = calls
                            .iter()
                            .filter_map(|call| {
                                let name = call.pointer("/function/name")?.as_str()?;
                                let args = call
                                    .pointer("/function/arguments")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("{}");
                                Some(format!("{{\"tool\":\"{name}\",\"arguments\":{args}}}"))
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        let mut content = message_text(message);
                        if !rendered.is_empty() {
                            if !content.is_empty() {
                                content.push('\n');
                            }
                            content.push_str(&rendered);
                        }
                        return json!({"role": "assistant", "content": content});
                    }
                }
            }
            message.clone()
        })
        .collect()
}

fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(|v| v.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn append_guidance(messages: &mut Vec<Value>, guidance: &str) {
    if let Some(first) = messages.first_mut() {
        if first.get("role").and_then(|v| v.as_str()) == Some("system") {
            match first.get_mut("content") {
                Some(Value::String(text)) => {
                    text.push_str("\n\n");
                    text.push_str(guidance);
                    return;
                }
                Some(Value::Array(parts)) => {
                    parts.push(json!({"type": "text", "text": guidance}));
                    return;
                }
                _ => {}
            }
        }
    }
    messages.insert(0, json!({"role": "system", "content": guidance}));
}

pub fn completion_body(completion: &ClientCompletion) -> Value {
    let mut message = json!({"role": "assistant", "content": completion.content});
    let finish = if completion.calls.is_empty() {
        "stop"
    } else {
        message["content"] = Value::Null;
        message["tool_calls"] = json!(openai_calls(&completion.calls));
        "tool_calls"
    };
    json!({
        "id": format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()),
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish
        }]
    })
}

pub fn completion_sse(completion: &ClientCompletion) -> String {
    let mut out = String::new();
    if completion.calls.is_empty() {
        push_sse(
            &mut out,
            &json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": completion.content}, "finish_reason": null}]}),
        );
        push_sse(
            &mut out,
            &json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        );
    } else {
        push_sse(
            &mut out,
            &json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": null}, "finish_reason": null}]}),
        );
        for (index, call) in completion.calls.iter().enumerate() {
            let args = if call.arguments_raw.is_empty() { "{}".to_string() } else { call.arguments_raw.clone() };
            push_sse(
                &mut out,
                &json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": index,
                    "id": call.id,
                    "type": "function",
                    "function": {"name": call.name, "arguments": ""}
                }]}, "finish_reason": null}]}),
            );
            push_sse(
                &mut out,
                &json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": index,
                    "function": {"arguments": args}
                }]}, "finish_reason": null}]}),
            );
        }
        push_sse(
            &mut out,
            &json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        );
    }
    out.push_str("data: [DONE]\n\n");
    out
}

fn openai_calls(calls: &[ToolCall]) -> Vec<Value> {
    calls
        .iter()
        .map(|call| {
            json!({
                "id": call.id,
                "type": "function",
                "function": {
                    "name": call.name,
                    "arguments": if call.arguments_raw.is_empty() { "{}".to_string() } else { call.arguments_raw.clone() }
                }
            })
        })
        .collect()
}

fn push_sse(out: &mut String, value: &Value) {
    out.push_str("data: ");
    out.push_str(&value.to_string());
    out.push_str("\n\n");
}

pub fn encode(completion: &ClientCompletion, stream: bool) -> Response {
    if stream {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/event-stream"), (header::CACHE_CONTROL, "no-cache")],
            completion_sse(completion),
        )
            .into_response();
    }
    (StatusCode::OK, Json(completion_body(completion))).into_response()
}

/// `/v1/chat/completions` when the client sent its own tools.
/// The daemon translates the model reply and does not execute those tools.
pub async fn handle(state: GatewayState, body: Value) -> Response {
    let Some(tools) = client_tool_list(&body) else {
        return openai_error(StatusCode::BAD_REQUEST, "tools are required");
    };
    let requested = match body.get("model").and_then(|v| v.as_str()).filter(|m| !m.is_empty()) {
        Some(model) => model.to_string(),
        None => return openai_error(StatusCode::BAD_REQUEST, "missing field `model`"),
    };
    let messages = match body.get("messages").and_then(|v| v.as_array()) {
        Some(messages) if !messages.is_empty() => messages.clone(),
        _ => return openai_error(StatusCode::BAD_REQUEST, "missing field `messages`"),
    };
    let model = match requested.strip_prefix("swarm/") {
        Some(role) => match state.swarm.registry().read().unwrap().candidates_for_role(role).first().map(|m| m.id.clone()) {
            Some(id) => id,
            None => return openai_error(StatusCode::NOT_FOUND, format!("no model assigned to role {requested}")),
        },
        None => requested,
    };
    let resolved: Resolved = match crate::data::agent::resolve(&state, "swarm", &model, None).await {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let mode = if let Some(protocol) = state.tools.book().resolve(&model) {
        match body.get("protocol").and_then(|v| v.as_str()).unwrap_or("auto") {
            "auto" | "" => protocol.as_str(),
            other => other,
        }
    } else {
        body.get("protocol").and_then(|v| v.as_str()).unwrap_or("auto")
    };
    let temperature = body.get("temperature").and_then(|v| v.as_f64());
    let max_tokens = body.get("max_tokens").and_then(|v| v.as_u64());
    let stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let translated = translate(
        state.tools.http(),
        &resolved.kind,
        &model,
        messages,
        &tools,
        mode,
        state.request_timeout,
        temperature,
        max_tokens,
        state.tools.limits().max_format_retries,
    )
    .await;
    drop(resolved);
    match translated {
        Ok((completion, protocol)) => {
            if !completion.calls.is_empty() {
                state.tools.book().remember(&model, protocol, "client-tools");
                state.tools.note_registry_capability(&model, protocol == Protocol::Native);
            }
            encode(&completion, stream)
        }
        Err(error) => openai_error(StatusCode::BAD_GATEWAY, error),
    }
}

fn openai_error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({"error": {"message": message.into(), "type": "invalid_request_error", "code": status.as_u16()}})),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::infer::ModelTurn;

    fn turn(content: &str, calls: Vec<ToolCall>) -> ModelTurn {
        ModelTurn {
            content: content.into(),
            tool_calls: calls,
            finish_reason: "stop".into(),
            truncated: false,
        }
    }

    #[test]
    fn structured_client_call_is_not_also_taken_from_text() {
        let allowed = tool_names(&[json!({"type":"function","function":{"name":"read_file"}})]);
        let structured = ToolCall::new("call_1", "read_file", json!({"path": "a.txt"}));
        let projected = project_turn(
            &turn(
                r#"{"tool":"read_file","arguments":{"path":"a.txt"}}"#,
                vec![structured],
            ),
            &allowed,
        );
        assert_eq!(projected.calls.len(), 1);
        assert_eq!(projected.calls[0].id, "call_1");
    }

    #[test]
    fn text_call_becomes_one_client_tool_call_and_long_prose_does_not() {
        let allowed = tool_names(&[json!({"type":"function","function":{"name":"write_to_file"}})]);
        let projected = project_turn(
            &turn(r#"{"name":"write_to_file","arguments":{"path":"main.py","content":"print(1)"}}"#, vec![]),
            &allowed,
        );
        assert_eq!(projected.calls.len(), 1);
        assert_eq!(projected.calls[0].name, "write_to_file");
        let prose = format!("{}{{\"name\":\"write_to_file\",\"arguments\":{{\"path\":\"x\"}}}}", "word ".repeat(150));
        let projected = project_turn(&turn(&prose, vec![]), &allowed);
        assert!(projected.calls.is_empty());
    }

    #[test]
    fn sse_uses_openai_tool_calls_and_does_not_repeat_the_json() {
        let completion = ClientCompletion {
            content: String::new(),
            calls: vec![ToolCall::new("call_9", "execute_command", json!({"command": "python3 main.py"}))],
        };
        let sse = completion_sse(&completion);
        assert!(sse.contains("\"tool_calls\""));
        assert!(sse.contains("execute_command"));
        assert!(sse.contains("finish_reason\":\"tool_calls") || sse.contains("\"finish_reason\":\"tool_calls\""));
        assert!(sse.contains("data: [DONE]"));
        assert_eq!(sse.matches("execute_command").count(), 1);
        let body = completion_body(&completion);
        assert!(body["choices"][0]["message"]["content"].is_null());
        assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
    }

    #[tokio::test]
    async fn client_json_is_translated_and_not_executed() {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits2 = std::sync::Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |body: axum::Json<Value>| {
                let hits2 = std::sync::Arc::clone(&hits2);
                async move {
                    let n = hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if n == 0 {
                        assert!(body["tools"].is_array());
                        axum::Json(json!({
                            "choices": [{
                                "message": {"role": "assistant", "content": "{\"name\":\"write_to_file\",\"arguments\":{\"path\":\"app.py\",\"content\":\"print(1)\"}}"},
                                "finish_reason": "stop"
                            }]
                        }))
                    } else {
                        let roles: Vec<_> = body["messages"].as_array().unwrap().iter().filter_map(|m| m.get("role").and_then(|v| v.as_str())).collect();
                        assert!(roles.contains(&"tool"), "client tool result is context, not a second execution: {roles:?}");
                        axum::Json(json!({
                            "choices": [{
                                "message": {"role": "assistant", "content": "wrote app.py"},
                                "finish_reason": "stop"
                            }]
                        }))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        let kind = InferKind::OpenAi { base: format!("http://{addr}") };
        let tools = vec![json!({"type":"function","function":{"name":"write_to_file","parameters":{"type":"object"}}})];
        let (first, _) = translate(
            &client,
            &kind,
            "m",
            vec![json!({"role":"user","content":"create app.py"})],
            &tools,
            "auto",
            Duration::from_secs(10),
            Some(0.0),
            Some(128),
            2,
        )
        .await
        .unwrap();
        assert_eq!(first.calls.len(), 1);
        assert_eq!(first.calls[0].name, "write_to_file");
        assert!(first.content.is_empty());
        let (second, _) = translate(
            &client,
            &kind,
            "m",
            vec![
                json!({"role":"user","content":"create app.py"}),
                json!({"role":"assistant","content": null, "tool_calls": [{
                    "id": first.calls[0].id,
                    "type": "function",
                    "function": {"name": "write_to_file", "arguments": first.calls[0].arguments_raw}
                }]}),
                json!({"role":"tool","tool_call_id": first.calls[0].id, "content": "wrote app.py"}),
            ],
            &tools,
            "auto",
            Duration::from_secs(10),
            Some(0.0),
            Some(128),
            2,
        )
        .await
        .unwrap();
        assert!(second.calls.is_empty(), "a tool result from the client is not executed again");
        assert_eq!(second.content, "wrote app.py");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn a_generic_http_400_is_not_a_tool_rejection() {
        assert!(!tools_rejected("inference HTTP 400: context length exceeded"));
        assert!(tools_rejected("HTTP 400: tools are not supported by this model"));
    }

    #[tokio::test]
    async fn an_invented_tool_name_is_retried_with_the_client_list() {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits2 = std::sync::Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |body: axum::Json<Value>| {
                let hits2 = std::sync::Arc::clone(&hits2);
                async move {
                    let n = hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if n == 0 {
                        axum::Json(json!({
                            "choices": [{
                                "message": {"role": "assistant", "content": "{\"tool\":\"generator\",\"arguments\":{\"path\":\"x\"}}"},
                                "finish_reason": "stop"
                            }]
                        }))
                    } else {
                        let last = body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap_or("");
                        assert!(last.contains("write_to_file"), "{last}");
                        axum::Json(json!({
                            "choices": [{
                                "message": {"role": "assistant", "content": "{\"name\":\"write_to_file\",\"arguments\":{\"path\":\"a.py\",\"content\":\"x\"}}"},
                                "finish_reason": "stop"
                            }]
                        }))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        let tools = vec![json!({"type":"function","function":{"name":"write_to_file","parameters":{"type":"object"}}})];
        let (completion, _) = translate(
            &client,
            &InferKind::OpenAi { base: format!("http://{addr}") },
            "m",
            vec![json!({"role":"user","content":"build it"})],
            &tools,
            "auto",
            Duration::from_secs(10),
            Some(0.0),
            Some(128),
            2,
        )
        .await
        .unwrap();
        assert_eq!(completion.calls.len(), 1);
        assert_eq!(completion.calls[0].name, "write_to_file");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
