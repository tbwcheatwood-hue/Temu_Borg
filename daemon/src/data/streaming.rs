//! Data plane: streaming proxy to node LM Studio APIs.
//!
//! Forwards chat-completion requests (streaming + non-streaming) to the
//! selected peer node's LM Studio REST API and relays the response back to
//! the client. The gateway never runs inference itself.

use crate::data::routing::RouteTarget;
use crate::lms::{LmsError, LmsResult};
use axum::body::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::pin::Pin;
use tracing;
use uuid::Uuid;

/// Request body for chat completions (flexible passthrough).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ChatCompletionRequest {
    pub model: String,
    pub messages: Vec<serde_json::Value>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub top_p: Option<f32>,
    #[serde(default)]
    pub top_k: Option<i32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub seed: Option<u64>,
}

/// Non-streaming completion response.
#[derive(Debug, Serialize)]
pub struct CompletionResponse {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub model: String,
    pub choices: Vec<serde_json::Value>,
    pub usage: serde_json::Value,
}

/// Stream chunk forwarded to client (OpenAI-compatible SSE).
#[derive(Debug, Serialize)]
pub struct SseChunk {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub model: String,
    pub choices: Vec<serde_json::Value>,
}

/// HTTP client for proxying to remote LM Studio instances.
pub struct ProxyClient {
    client: Client,
}

impl ProxyClient {
    pub fn new() -> Self {
        Self {
            client: Client::builder()
                .timeout(std::time::Duration::from_secs(600))
                .build()
                .expect("building proxy client"),
        }
    }

    /// Forward a non-streaming chat completion to the target node.
    pub async fn chat_completion(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
    ) -> LmsResult<CompletionResponse> {
        let url = format!("{}/v1/chat/completions", target.inference_addr);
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

        let resp = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| LmsError::Unavailable(format!("proxy request failed: {e}")))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(LmsError::ApiError(status.as_u16(), text));
        }
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| LmsError::CliError(format!("parse: {e}")))?;
        let choices = value
            .get("choices")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let usage = value
            .get("usage")
            .cloned()
            .unwrap_or(serde_json::json!({}));
        Ok(CompletionResponse {
            id: value
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            object: "chat.completion".to_string(),
            created: value.get("created").and_then(|v| v.as_i64()).unwrap_or(0),
            model: value
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or(&req.model)
                .to_string(),
            choices,
            usage,
        })
    }

    /// Forward a streaming chat completion to the target node.
    ///
    /// Returns a byte stream of SSE chunks to relay to the client.
    pub async fn stream_chat_completion(
        &self,
        target: &RouteTarget,
        req: &ChatCompletionRequest,
    ) -> LmsResult<
        Pin<Box<dyn Stream<Item = Result<Bytes, axum::Error>> + Send>>,
    > {
        let url = format!("{}/v1/chat/completions", target.inference_addr);
        let mut body = serde_json::json!({
            "model": req.model,
            "messages": req.messages,
            "stream": true,
        });
        if let Some(t) = req.temperature { body["temperature"] = serde_json::json!(t); }
        if let Some(p) = req.top_p { body["top_p"] = serde_json::json!(p); }
        if let Some(k) = req.top_k { body["top_k"] = serde_json::json!(k); }
        if let Some(mt) = req.max_tokens { body["max_tokens"] = serde_json::json!(mt); }

        let resp = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| LmsError::Unavailable(format!("proxy stream failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(LmsError::ApiError(status.as_u16(), text));
        }

        let id = Uuid::new_v4().to_string();
        let created = chrono::Utc::now().timestamp();
        let model = req.model.clone();

        let stream = resp
            .bytes_stream()
            .map_err(|e| axum::Error::new(std::io::Error::new(std::io::ErrorKind::Other, e)))
            .map(move |chunk| -> Result<Bytes, axum::Error> {
                let chunk = chunk?;
                // Wrap each upstream SSE chunk as a client-facing SSE event.
                let chunk_str = String::from_utf8_lossy(&chunk[..]);
                let mut out = String::new();
                for line in chunk_str.lines() {
                    let trimmed = line.trim();
                    if trimmed.starts_with("data:") {
                        let data = trimmed.trim_start_matches("data:").trim();
                        if data == "[DONE]" {
                            out.push_str("data: [DONE]\n\n");
                        } else {
                            out.push_str(&format!(
                                "data: {}\n\n",
                                serde_json::to_string(&SseChunk {
                                    id: id.clone(),
                                    object: "chat.completion.chunk".to_string(),
                                    created,
                                    model: model.clone(),
                                    choices: vec![serde_json::json!({
                                        "index": 0,
                                        "delta": serde_json::from_str::<serde_json::Value>(data).unwrap_or(serde_json::json!({})),
                                        "finish_reason": None::<Option<String>>,
                                    })]
                                }).unwrap_or_else(|_| data.to_string())
                            ));
                        }
                    }
                }
                Ok(Bytes::from(out))
            });
        Ok(Box::pin(stream))
    }
}

impl Default for ProxyClient {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_chunk_serializes() {
        let c = SseChunk {
            id: "1".into(),
            object: "chat.completion.chunk".into(),
            created: 0,
            model: "m".into(),
            choices: vec![serde_json::json!({"index": 0})],
        };
        let s = serde_json::to_string(&c).unwrap();
        assert!(s.contains("chat.completion.chunk"));
    }
}
