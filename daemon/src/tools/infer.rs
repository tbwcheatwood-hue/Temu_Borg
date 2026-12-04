//! One model turn against an OpenAI-compatible server or Ollama.
//!
//! OpenAI-compatible covers LM Studio, llama.cpp `llama-server`, and Ollama's
//! `/v1` endpoint. Ollama's own `/api/chat` is a separate dialect: tool
//! arguments are objects, and streams are newline-delimited JSON.

use super::assemble::Assembler;
use super::extract::parse_relaxed;
use super::format::ToolCall;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub enum InferKind {
    /// Base URL with no `/v1` suffix, for example `http://127.0.0.1:1234`.
    OpenAi { base: String },
    /// Remote swarm worker gateway URL requiring Ed25519 request signing and `x-swarm-local-only: 1`.
    SwarmGateway {
        base: String,
        node_client: std::sync::Arc<crate::control::swarm_broker::NodeClient>,
    },
    /// Ollama origin, for example `http://127.0.0.1:11434`.
    Ollama { base: String },
}

impl std::fmt::Debug for InferKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InferKind::OpenAi { base } => f.debug_struct("OpenAi").field("base", base).finish(),
            InferKind::SwarmGateway { base, .. } => {
                f.debug_struct("SwarmGateway").field("base", base).finish()
            }
            InferKind::Ollama { base } => f.debug_struct("Ollama").field("base", base).finish(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TurnDelta {
    pub text: String,
    pub tool_index: Option<usize>,
    pub tool_id: String,
    pub tool_name: String,
    pub arguments_delta: String,
}

#[derive(Clone, Debug)]
pub struct ModelTurn {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: String,
    pub truncated: bool,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub ttft_ms: Option<u64>,
    pub duration_ms: u64,
}

#[allow(clippy::too_many_arguments)]
pub async fn complete(
    client: &reqwest::Client,
    kind: &InferKind,
    model: &str,
    messages: &[Value],
    tools: Option<&[Value]>,
    timeout: Duration,
    temperature: Option<f64>,
    max_tokens: Option<u64>,
    mut on_delta: impl FnMut(TurnDelta),
) -> Result<ModelTurn, String> {
    match kind {
        InferKind::OpenAi { base } => {
            openai_turn(client, base, None, model, messages, tools, timeout, temperature, max_tokens, &mut on_delta).await
        }
        InferKind::SwarmGateway { base, node_client } => {
            openai_turn(client, base, Some(node_client.as_ref()), model, messages, tools, timeout, temperature, max_tokens, &mut on_delta).await
        }
        InferKind::Ollama { base } => {
            ollama_turn(client, base, model, messages, tools, timeout, temperature, max_tokens, &mut on_delta).await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn openai_turn(
    client: &reqwest::Client,
    base: &str,
    signer: Option<&crate::control::swarm_broker::NodeClient>,
    model: &str,
    messages: &[Value],
    tools: Option<&[Value]>,
    timeout: Duration,
    temperature: Option<f64>,
    max_tokens: Option<u64>,
    on_delta: &mut impl FnMut(TurnDelta),
) -> Result<ModelTurn, String> {
    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "temperature": temperature.unwrap_or(0.2),
    });
    if let Some(max_tokens) = max_tokens {
        body["max_tokens"] = json!(max_tokens);
    }
    if let Some(tools) = tools
        && !tools.is_empty()
    {
        body["tools"] = json!(tools);
        body["tool_choice"] = json!("auto");
    }
    let started = Instant::now();
    let url = format!("{}/v1/chat/completions", base.trim_end_matches('/'));
    let body_bytes = serde_json::to_vec(&body).map_err(|e| format!("serialize inference body: {e}"))?;
    let mut req = client
        .post(&url)
        .timeout(timeout)
        .header(reqwest::header::CONTENT_TYPE, "application/json");
    if let Some(nc) = signer {
        req = req.header("x-swarm-local-only", "1");
        let sig_headers = nc
            .sign_headers("POST", "/v1/chat/completions", &body_bytes)
            .map_err(|e| format!("sign inference request: {e}"))?;
        req = req.headers(sig_headers);
    }
    let response = req
        .body(body_bytes)
        .send()
        .await
        .map_err(|e| format!("inference request failed: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        return Err(format!("inference HTTP {}: {}", status.as_u16(), clip(&text)));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if content_type.contains("application/json") && !content_type.contains("text/event-stream") {
        let value: Value = response.json().await.map_err(|e| format!("inference JSON: {e}"))?;
        let mut turn = turn_from_openai_json(&value, on_delta);
        turn.duration_ms = started.elapsed().as_millis() as u64;
        if turn.ttft_ms.is_none() && (!turn.content.is_empty() || !turn.tool_calls.is_empty()) {
            turn.ttft_ms = Some(turn.duration_ms);
        }
        return Ok(turn);
    }
    let mut assembler = Assembler::new();
    let mut content = String::new();
    let mut finish = String::from("stop");
    let mut prompt_tokens: Option<u64> = None;
    let mut completion_tokens: Option<u64> = None;
    let mut ttft_ms: Option<u64> = None;
    let mut buf = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("inference stream: {e}"))?;
        buf.extend_from_slice(&chunk);
        while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            let line = buf.drain(..=pos).collect::<Vec<u8>>();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim();
            let Some(data) = line.strip_prefix("data:") else { continue };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(data) else { continue };
            if let Some(pt) = value.pointer("/usage/prompt_tokens").and_then(|v| v.as_u64()) {
                prompt_tokens = Some(pt);
            }
            if let Some(ct) = value.pointer("/usage/completion_tokens").and_then(|v| v.as_u64()) {
                completion_tokens = Some(ct);
            }
            absorb_openai_chunk(&value, &mut content, &mut assembler, &mut finish, &mut |delta| {
                if ttft_ms.is_none()
                    && (!delta.text.is_empty()
                        || !delta.arguments_delta.is_empty()
                        || !delta.tool_name.is_empty())
                {
                    ttft_ms = Some(started.elapsed().as_millis() as u64);
                }
                on_delta(delta);
            });
        }
    }
    Ok(ModelTurn {
        content,
        tool_calls: assembler.finish("call"),
        finish_reason: finish.clone(),
        truncated: finish == "length",
        prompt_tokens,
        completion_tokens,
        ttft_ms,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

fn turn_from_openai_json(value: &Value, on_delta: &mut impl FnMut(TurnDelta)) -> ModelTurn {
    let mut content = String::new();
    let mut assembler = Assembler::new();
    let mut finish = value
        .pointer("/choices/0/finish_reason")
        .and_then(|v| v.as_str())
        .unwrap_or("stop")
        .to_string();
    if let Some(message) = value.pointer("/choices/0/message") {
        if let Some(text) = message.get("content").and_then(|v| v.as_str()) {
            content.push_str(text);
            on_delta(TurnDelta {
                text: text.to_string(),
                tool_index: None,
                tool_id: String::new(),
                tool_name: String::new(),
                arguments_delta: String::new(),
            });
        }
        if let Some(calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
            for (index, call) in calls.iter().enumerate() {
                push_openai_call(index, call, &mut assembler, on_delta, true);
            }
        }
    }
    if finish.is_empty() {
        finish = "stop".into();
    }
    let prompt_tokens = value.pointer("/usage/prompt_tokens").and_then(|v| v.as_u64());
    let completion_tokens = value.pointer("/usage/completion_tokens").and_then(|v| v.as_u64());
    ModelTurn {
        content,
        tool_calls: assembler.finish("call"),
        finish_reason: finish.clone(),
        truncated: finish == "length",
        prompt_tokens,
        completion_tokens,
        ttft_ms: None,
        duration_ms: 0,
    }
}

fn absorb_openai_chunk(
    value: &Value,
    content: &mut String,
    assembler: &mut Assembler,
    finish: &mut String,
    on_delta: &mut impl FnMut(TurnDelta),
) {
    let Some(choice) = value.pointer("/choices/0") else { return };
    if let Some(reason) = choice.get("finish_reason").and_then(|v| v.as_str())
        && !reason.is_empty()
    {
        *finish = reason.to_string();
    }
    let Some(delta) = choice.get("delta") else { return };
    if let Some(text) = delta.get("content").and_then(|v| v.as_str())
        && !text.is_empty()
    {
        content.push_str(text);
        on_delta(TurnDelta {
            text: text.to_string(),
            tool_index: None,
            tool_id: String::new(),
            tool_name: String::new(),
            arguments_delta: String::new(),
        });
    }
    if let Some(calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
        for call in calls {
            let index = call.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            push_openai_call(index, call, assembler, on_delta, false);
        }
    }
}

fn push_openai_call(
    index: usize,
    call: &Value,
    assembler: &mut Assembler,
    on_delta: &mut impl FnMut(TurnDelta),
    replace_arguments: bool,
) {
    let id = call.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let function = call.get("function").unwrap_or(call);
    let name = function.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let arguments = match function.get("arguments") {
        Some(Value::String(text)) => text.clone(),
        Some(value) if !value.is_null() => serde_json::to_string(value).unwrap_or_default(),
        _ => String::new(),
    };
    assembler.push(
        index,
        Some(id),
        Some(name),
        if arguments.is_empty() { None } else { Some(arguments.as_str()) },
        replace_arguments,
    );
    if !name.is_empty() || !arguments.is_empty() || !id.is_empty() {
        on_delta(TurnDelta {
            text: String::new(),
            tool_index: Some(index),
            tool_id: id.to_string(),
            tool_name: name.to_string(),
            arguments_delta: arguments,
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn ollama_turn(
    client: &reqwest::Client,
    base: &str,
    model: &str,
    messages: &[Value],
    tools: Option<&[Value]>,
    timeout: Duration,
    temperature: Option<f64>,
    max_tokens: Option<u64>,
    on_delta: &mut impl FnMut(TurnDelta),
) -> Result<ModelTurn, String> {
    let mut body = json!({
        "model": model,
        "messages": ollama_messages(messages),
        "stream": true,
        "options": {"temperature": temperature.unwrap_or(0.2)},
    });
    if let Some(max_tokens) = max_tokens {
        body["options"]["num_predict"] = json!(max_tokens);
    }
    if let Some(tools) = tools
        && !tools.is_empty()
    {
        body["tools"] = json!(tools);
    }
    let started = Instant::now();
    let url = format!("{}/api/chat", base.trim_end_matches('/'));
    let response = client
        .post(&url)
        .timeout(timeout)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("ollama request failed: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        return Err(format!("ollama HTTP {}: {}", status.as_u16(), clip(&text)));
    }
    let mut assembler = Assembler::new();
    let mut content = String::new();
    let mut finish = String::from("stop");
    let mut prompt_tokens: Option<u64> = None;
    let mut completion_tokens: Option<u64> = None;
    let mut ttft_ms: Option<u64> = None;
    let mut buf = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("ollama stream: {e}"))?;
        buf.extend_from_slice(&chunk);
        while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            let line = buf.drain(..=pos).collect::<Vec<u8>>();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(line) else { continue };
            if let Some(text) = value.pointer("/message/content").and_then(|v| v.as_str())
                && !text.is_empty()
            {
                if ttft_ms.is_none() {
                    ttft_ms = Some(started.elapsed().as_millis() as u64);
                }
                content.push_str(text);
                on_delta(TurnDelta {
                    text: text.to_string(),
                    tool_index: None,
                    tool_id: String::new(),
                    tool_name: String::new(),
                    arguments_delta: String::new(),
                });
            }
            if let Some(calls) = value.pointer("/message/tool_calls").and_then(|v| v.as_array()) {
                for (index, call) in calls.iter().enumerate() {
                    if ttft_ms.is_none() {
                        ttft_ms = Some(started.elapsed().as_millis() as u64);
                    }
                    push_openai_call(index, call, &mut assembler, on_delta, true);
                }
            }
            if let Some(pt) = value.get("prompt_eval_count").and_then(|v| v.as_u64()) {
                prompt_tokens = Some(pt);
            }
            if let Some(ct) = value.get("eval_count").and_then(|v| v.as_u64()) {
                completion_tokens = Some(ct);
            }
            if value.get("done").and_then(|v| v.as_bool()).unwrap_or(false)
                && value.get("done_reason").and_then(|v| v.as_str()) == Some("length")
            {
                finish = "length".into();
            }
        }
    }
    Ok(ModelTurn {
        content,
        tool_calls: assembler.finish("call"),
        finish_reason: finish.clone(),
        truncated: finish == "length",
        prompt_tokens,
        completion_tokens,
        ttft_ms,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

fn ollama_messages(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            let mut copy = message.clone();
            if let Some(calls) = copy.get_mut("tool_calls").and_then(|v| v.as_array_mut()) {
                for call in calls.iter_mut() {
                    let raw = call
                        .pointer("/function/arguments")
                        .and_then(|v| v.as_str())
                        .or_else(|| call.get("arguments").and_then(|v| v.as_str()))
                        .map(|text| text.to_string());
                    if let Some(raw) = raw
                        && let Some(parsed) = parse_relaxed(&raw)
                    {
                        if call.get("function").is_some() {
                            call["function"]["arguments"] = parsed;
                        } else {
                            call["arguments"] = parsed;
                        }
                    }
                }
            }
            if copy.get("content").map(|v| v.is_null()).unwrap_or(true) {
                copy["content"] = json!("");
            }
            copy
        })
        .collect()
}

fn clip(text: &str) -> String {
    let mut end = text.len().min(500);
    while !text.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    text[..end].to_string()
}

pub fn loopback_base(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "::1"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn assembles_split_openai_sse_tool_calls() {
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|| async {
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"write_file\",\"arguments\":\"\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\",\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"content\\\":\\\"hi\\\"}\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                    "data: [DONE]\n\n",
                );
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        let mut pieces = String::new();
        let turn = complete(
            &client,
            &InferKind::OpenAi { base: format!("http://{addr}") },
            "m",
            &[json!({"role":"user","content":"go"})],
            Some(&[json!({"type":"function","function":{"name":"write_file"}})]),
            Duration::from_secs(10),
            None,
            None,
            |delta| pieces.push_str(&delta.arguments_delta),
        )
        .await
        .unwrap();
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].name, "write_file");
        assert_eq!(turn.tool_calls[0].arguments["path"], "a.txt");
        assert_eq!(turn.tool_calls[0].arguments["content"], "hi");
        assert!(pieces.contains("a.txt"));
        assert!(loopback_base("http://127.0.0.1:9"));
        assert!(!loopback_base("http://example.com"));
        assert!(!loopback_base("http://127.0.0.1:9@evil.example/v1"));
    }

    #[tokio::test]
    async fn swarm_gateway_signs_requests_and_sets_local_only_header() {
        let nonces = std::sync::Arc::new(crate::auth::NonceCache::default());
        let nonces_srv = std::sync::Arc::clone(&nonces);
        let ident = crate::identity::NodeIdentity::generate("signer".into()).unwrap();
        let node_client = std::sync::Arc::new(crate::control::swarm_broker::NodeClient::new(
            ident.signing_key().unwrap(),
            ident.id(),
            ident.public_key_hex(),
            Duration::from_secs(5),
        ));

        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let nonces = std::sync::Arc::clone(&nonces_srv);
                async move {
                    let local_only = headers
                        .get("x-swarm-local-only")
                        .and_then(|v| v.to_str().ok());
                    assert_eq!(local_only, Some("1"));
                    let auth = crate::auth::NodeRequestAuth::parse(&headers).unwrap();
                    auth.verify("POST", "/v1/chat/completions", &body, &nonces)
                        .unwrap();
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        "data: {\"choices\":[{\"delta\":{\"content\":\"signed-ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = reqwest::Client::new();
        let turn = complete(
            &client,
            &InferKind::SwarmGateway {
                base: format!("http://{addr}"),
                node_client,
            },
            "qwen-test",
            &[json!({"role":"user","content":"ping"})],
            None,
            Duration::from_secs(10),
            None,
            None,
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(turn.content, "signed-ok");
    }
}
