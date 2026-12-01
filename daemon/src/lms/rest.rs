//! LM Studio local REST API client (`http://127.0.0.1:1234/v1`).
//!
//! Used for model listing, chat completions, and streaming. This is the
//! version-stable surface; the `lms` CLI is reserved for lifecycle commands
//! that the REST API does not expose.

use crate::lms::{
    CompletionChoice, CompletionResponse, CompletionUsage, InferenceRequest, LmsError, LmsModel,
    LmsResult, Message, StreamChunk,
};
use crate::lms::adapter_trait::{StreamChoice, StreamDelta};
use anyhow::{Context, Result};
use futures_util::{Stream, StreamExt, TryStreamExt};
use reqwest::{Client, StatusCode};
use std::pin::Pin;
use std::time::Duration;

const DEFAULT_BASE: &str = "http://127.0.0.1:1234";

/// HTTP client for the LM Studio local API.
pub struct LmsRest {
    client: Client,
    base: String,
}

impl LmsRest {
    pub fn new(base: Option<&str>) -> Self {
        let base = base.unwrap_or(DEFAULT_BASE).trim_end_matches('/').to_string();
        let client = Client::builder()
            .timeout(Duration::from_secs(600))
            .build()
            .expect("building reqwest client");
        Self { client, base }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// GET `/v1/models`.
    pub async fn list_models(&self) -> LmsResult<Vec<LmsModel>> {
        let url = format!("{}/v1/models", self.base);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| LmsError::Unavailable(format!("models request failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(LmsError::ApiError(
                resp.status().as_u16(),
                resp.text().await.unwrap_or_default(),
            ));
        }
        let value: serde_json::Value = resp.json().await.map_err(|e| {
            LmsError::CliError(format!("parsing models response: {e}"))
        })?;
        let data = value.get("data").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let mut out = Vec::new();
        for item in data {
            let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("unknown").to_string();
            out.push(LmsModel {
                identifier: id,
                display_name: item.get("object").and_then(|v| v.as_str()).map(|s| s.to_string()),
                loaded: item.get("loaded").and_then(|v| v.as_bool()).unwrap_or(false),
                context_length: item.get("context_length").and_then(|v| v.as_u64()).map(|v| v as u32),
                ..Default::default()
            });
        }
        Ok(out)
    }

    /// POST `/v1/chat/completions` (non-streaming).
    pub async fn chat_completion(&self, req: &InferenceRequest) -> LmsResult<CompletionResponse> {
        let url = format!("{}/v1/chat/completions", self.base);
        let mut body = serde_json::json!({
            "model": req.model,
            "messages": req.messages,
            "stream": false,
        });
        if let Some(t) = req.temperature { body["temperature"] = serde_json::json!(t); }
        if let Some(p) = req.top_p { body["top_p"] = serde_json::json!(p); }
        if let Some(k) = req.top_k { body["top_k"] = serde_json::json!(k); }
        if let Some(mt) = req.max_tokens { body["max_tokens"] = serde_json::json!(mt); }
        if let Some(s) = req.seed { body["seed"] = serde_json::json!(s); }

        let resp = self.client.post(&url).json(&body).send().await.map_err(|e| {
            LmsError::Unavailable(format!("chat completion request failed: {e}"))
        })?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(LmsError::ApiError(status.as_u16(), text));
        }
        let value: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
            LmsError::CliError(format!("parsing completion response: {e}"))
        })?;
        let choices = value.get("choices").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let mut out_choices = Vec::new();
        for c in choices {
            let msg = c.get("message").cloned().unwrap_or_default();
            out_choices.push(CompletionChoice {
                index: c.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                message: Message {
                    role: msg.get("role").and_then(|v| v.as_str()).unwrap_or("assistant").to_string(),
                    content: msg.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                },
                finish_reason: c.get("finish_reason").and_then(|v| v.as_str()).map(|s| s.to_string()),
            });
        }
        let usage = value.get("usage").and_then(|v| {
            Some(CompletionUsage {
                prompt_tokens: v.get("prompt_tokens").and_then(|v| v.as_u64()).map(|v| v as u32),
                completion_tokens: v.get("completion_tokens").and_then(|v| v.as_u64()).map(|v| v as u32),
                total_tokens: v.get("total_tokens").and_then(|v| v.as_u64()).map(|v| v as u32),
            })
        });
        Ok(CompletionResponse {
            id: value.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            model: value.get("model").and_then(|v| v.as_str()).unwrap_or(&req.model).to_string(),
            created: value.get("created").and_then(|v| v.as_i64()).unwrap_or(0),
            choices: out_choices,
            usage,
        })
    }

    /// POST `/v1/chat/completions` with `stream: true`; yields parsed SSE chunks.
    pub async fn stream_chat_completion(
        &self,
        req: &InferenceRequest,
    ) -> LmsResult<
        Box<dyn Stream<Item = LmsResult<StreamChunk>> + Unpin + Send>,
    > {
        let url = format!("{}/v1/chat/completions", self.base);
        let mut body = serde_json::json!({
            "model": req.model,
            "messages": req.messages,
            "stream": true,
        });
        if let Some(t) = req.temperature { body["temperature"] = serde_json::json!(t); }
        if let Some(p) = req.top_p { body["top_p"] = serde_json::json!(p); }
        if let Some(k) = req.top_k { body["top_k"] = serde_json::json!(k); }
        if let Some(mt) = req.max_tokens { body["max_tokens"] = serde_json::json!(mt); }

        let resp = self.client.post(&url).json(&body).send().await.map_err(|e| {
            LmsError::Unavailable(format!("streaming request failed: {e}"))
        })?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(LmsError::ApiError(status.as_u16(), text));
        }

        let stream = resp
            .bytes_stream()
            .map_err(|e| LmsError::Unavailable(format!("stream read error: {e}")))
            .scan(String::new(), |buffer, chunk| {
                let chunk = match chunk {
                    Ok(c) => c,
                    Err(e) => return futures_util::future::ready(Some(Err(e))),
                };
                buffer.push_str(&String::from_utf8_lossy(&chunk.as_ref()));
                if let Some(pos) = buffer.find("\n\n") {
                    let block = buffer[..pos].to_string();
                    *buffer = buffer[pos + 2..].to_string();
                    futures_util::future::ready(parse_sse_block(&block).map(Ok))
                } else {
                    futures_util::future::ready(None)
                }
            });
        Ok(Box::new(stream))
    }
}

/// SSE block parser: extracts `data: ...` lines and parses JSON into StreamChunk.
fn parse_sse_block(block: &str) -> Option<StreamChunk> {
    let mut data_line: Option<&str> = None;
    for line in block.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("data:") {
            data_line = Some(rest.trim());
        }
    }
    let data = data_line?;
    if data == "[DONE]" {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(data).ok()?;
    let id = value.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let model = value.get("model").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let created = value.get("created").and_then(|v| v.as_i64()).unwrap_or(0);
    let choices = value.get("choices").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let mut out_choices = Vec::new();
    for c in choices {
        let delta = c.get("delta").cloned().unwrap_or_default();
        out_choices.push(StreamChoice {
            index: c.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            delta: StreamDelta {
                role: delta.get("role").and_then(|v| v.as_str()).map(|s| s.to_string()),
                content: delta.get("content").and_then(|v| v.as_str()).map(|s| s.to_string()),
            },
            finish_reason: c.get("finish_reason").and_then(|v| v.as_str()).map(|s| s.to_string()),
        });
    }
    Some(StreamChunk { id, model, created, choices: out_choices })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sse_data_chunk() {
        let block = "data: {\"id\":\"cmpl-1\",\"model\":\"m\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"}}]}\n\n";
        let c = parse_sse_block(block).unwrap();
        assert_eq!(c.id, "cmpl-1");
        assert_eq!(c.choices[0].delta.content.as_deref(), Some("hello"));
    }

    #[test]
    fn parse_sse_done_returns_none() {
        assert!(parse_sse_block("data: [DONE]\n\n").is_none());
    }
}
