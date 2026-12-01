//! LM Studio adapter trait and result types.
//!
//! The orchestrator manages existing LM Studio instances via the `lms` CLI
//! and the local REST API (`http://localhost:1234/v1`). This trait defines
//! the boundary; real and mock implementations live behind it.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Output of `lms status`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LmsStatus {
    pub version: Option<String>,
    pub server_running: bool,
    pub server_port: Option<u16>,
    pub models_loaded: Vec<String>,
    pub active_requests: Option<u32>,
    pub queue_depth: Option<u32>,
}

/// A model as reported by LM Studio.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LmsModel {
    pub identifier: String,
    pub display_name: Option<String>,
    pub architecture: Option<String>,
    pub parameter_count: Option<String>,
    pub quantization: Option<String>,
    pub context_length: Option<u32>,
    pub format: Option<String>,
    pub loaded: bool,
    pub size_bytes: Option<u64>,
}

/// Inference request forwarded to a node's LM Studio API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InferenceRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub top_k: Option<i32>,
    pub max_tokens: Option<u32>,
    pub stream: bool,
    pub seed: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
}

/// Streaming inference response chunk (OpenAI-compatible shape).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamChunk {
    pub id: String,
    pub model: String,
    pub created: i64,
    pub choices: Vec<StreamChoice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamChoice {
    pub index: u32,
    pub delta: StreamDelta,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StreamDelta {
    pub role: Option<String>,
    pub content: Option<String>,
}

/// Non-streaming completion response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionResponse {
    pub id: String,
    pub model: String,
    pub created: i64,
    pub choices: Vec<CompletionChoice>,
    pub usage: Option<CompletionUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionChoice {
    pub index: u32,
    pub message: Message,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CompletionUsage {
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
    pub total_tokens: Option<u32>,
}

/// Error from the LM Studio adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LmsError {
    LmsNotInstalled,
    CliError(String),
    ApiError(u16, String),
    ModelNotFound(String),
    ModelNotLoaded(String),
    LoadFailed(String),
    UnloadFailed(String),
    Unavailable(String),
    TimedOut,
}

impl std::fmt::Display for LmsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LmsError::LmsNotInstalled => write!(f, "LM Studio CLI (lms) not installed"),
            LmsError::CliError(s) => write!(f, "lms CLI error: {s}"),
            LmsError::ApiError(code, s) => write!(f, "LM Studio API error {code}: {s}"),
            LmsError::ModelNotFound(m) => write!(f, "model not found: {m}"),
            LmsError::ModelNotLoaded(m) => write!(f, "model not loaded: {m}"),
            LmsError::LoadFailed(m) => write!(f, "load failed: {m}"),
            LmsError::UnloadFailed(m) => write!(f, "unload failed: {m}"),
            LmsError::Unavailable(s) => write!(f, "unavailable: {s}"),
            LmsError::TimedOut => write!(f, "operation timed out"),
        }
    }
}

impl std::error::Error for LmsError {}

/// Result type used by the LM Studio adapter.
pub type LmsResult<T> = Result<T, LmsError>;

/// Capabilities of the local LM Studio installation.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BackendCapabilities {
    pub supports_distributed_inference: bool,
    pub supports_speculative_decoding: bool,
    pub supports_embeddings: bool,
    pub supports_tool_calling: bool,
    pub supports_vision: bool,
    pub cli_version: Option<String>,
}

/// The LM Studio adapter boundary. One implementation per node daemon.
#[async_trait]
pub trait LmsAdapter: Send + Sync + 'static {
    /// Detect whether LM Studio is installed locally.
    async fn is_installed(&self) -> bool;

    /// Return `lms status` parsed output.
    async fn status(&self) -> LmsResult<LmsStatus>;

    /// List available models via `/v1/models` (or `lms list`).
    async fn list_models(&self) -> LmsResult<Vec<LmsModel>>;

    /// Load a model on the local LM Studio instance.
    async fn load_model(
        &self,
        identifier: &str,
        gpu_allocation: Option<&str>,
    ) -> LmsResult<()>;

    /// Unload a model from the local LM Studio instance.
    async fn unload_model(&self, identifier: &str) -> LmsResult<()>;

    /// Check whether a specific model is currently loaded.
    async fn is_loaded(&self, identifier: &str) -> LmsResult<bool>;

    /// Submit a non-streaming chat completion to local LM Studio.
    async fn chat_completion(&self, req: &InferenceRequest) -> LmsResult<CompletionResponse>;

    /// Submit a streaming chat completion; caller consumes the byte stream.
    async fn stream_chat_completion(
        &self,
        req: &InferenceRequest,
    ) -> LmsResult<Box<dyn futures_util::Stream<Item = LmsResult<StreamChunk>> + Unpin + Send>>;

    /// Backend capability report (version-verified).
    async fn capabilities(&self) -> LmsResult<BackendCapabilities>;

    /// Estimated VRAM bytes required to load the model (weights only).
    async fn estimate_model_memory(&self, identifier: &str) -> LmsResult<Option<u64>>;
}

/// Mock adapter for tests and environments without LM Studio.
pub struct MockLmsAdapter {
    pub installed: bool,
    pub models: std::sync::RwLock<Vec<LmsModel>>,
    pub loaded: std::sync::RwLock<Vec<String>>,
    pub fail_load: std::sync::atomic::AtomicBool,
    pub fail_unload: std::sync::atomic::AtomicBool,
}

impl Default for MockLmsAdapter {
    fn default() -> Self {
        Self {
            installed: true,
            models: std::sync::RwLock::new(vec![]),
            loaded: std::sync::RwLock::new(vec![]),
            fail_load: std::sync::atomic::AtomicBool::new(false),
            fail_unload: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

#[async_trait]
impl LmsAdapter for MockLmsAdapter {
    async fn is_installed(&self) -> bool {
        self.installed
    }

    async fn status(&self) -> LmsResult<LmsStatus> {
        Ok(LmsStatus {
            version: Some("0.1.0-mock".into()),
            server_running: true,
            server_port: Some(1234),
            models_loaded: self.loaded.read().unwrap().clone(),
            active_requests: Some(0),
            queue_depth: Some(0),
        })
    }

    async fn list_models(&self) -> LmsResult<Vec<LmsModel>> {
        Ok(self.models.read().unwrap().clone())
    }

    async fn load_model(
        &self,
        identifier: &str,
        _gpu_allocation: Option<&str>,
    ) -> LmsResult<()> {
        if self.fail_load.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(LmsError::LoadFailed(format!("mock failure: {identifier}")));
        }
        let mut loaded = self.loaded.write().unwrap();
        if !loaded.contains(&identifier.to_string()) {
            loaded.push(identifier.to_string());
        }
        let mut models = self.models.write().unwrap();
        if !models.iter().any(|m| m.identifier == identifier) {
            models.push(LmsModel {
                identifier: identifier.to_string(),
                loaded: true,
                ..Default::default()
            });
        }
        Ok(())
    }

    async fn unload_model(&self, identifier: &str) -> LmsResult<()> {
        if self.fail_unload.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(LmsError::UnloadFailed(format!("mock failure: {identifier}")));
        }
        let mut loaded = self.loaded.write().unwrap();
        loaded.retain(|m| m != identifier);
        Ok(())
    }

    async fn is_loaded(&self, identifier: &str) -> LmsResult<bool> {
        Ok(self.loaded.read().unwrap().contains(&identifier.to_string()))
    }

    async fn chat_completion(
        &self,
        _req: &InferenceRequest,
    ) -> LmsResult<CompletionResponse> {
        Ok(CompletionResponse {
            id: "chatcmpl-mock".into(),
            model: "mock".into(),
            created: chrono::Utc::now().timestamp(),
            choices: vec![CompletionChoice {
                index: 0,
                message: Message {
                    role: "assistant".into(),
                    content: "mock completion".into(),
                },
                finish_reason: Some("stop".into()),
            }],
            usage: Some(CompletionUsage::default()),
        })
    }

    async fn stream_chat_completion(
        &self,
        _req: &InferenceRequest,
    ) -> LmsResult<
        Box<dyn futures_util::Stream<Item = LmsResult<StreamChunk>> + Unpin + Send>,
    > {
        let mut chunks = vec![StreamChunk {
            id: "chatcmpl-mock".into(),
            model: "mock".into(),
            created: chrono::Utc::now().timestamp(),
            choices: vec![StreamChoice {
                index: 0,
                delta: StreamDelta {
                    role: Some("assistant".into()),
                    content: Some("mock ".into()),
                },
                finish_reason: None,
            }],
        }];
        chunks.push(StreamChunk {
            id: "chatcmpl-mock".into(),
            model: "mock".into(),
            created: chrono::Utc::now().timestamp(),
            choices: vec![StreamChoice {
                index: 0,
                delta: StreamDelta::default(),
                finish_reason: Some("stop".into()),
            }],
        });
        Ok(Box::new(futures_util::stream::iter(
            chunks.into_iter().map(Ok),
        )))
    }

    async fn capabilities(&self) -> LmsResult<BackendCapabilities> {
        Ok(BackendCapabilities {
            supports_distributed_inference: false,
            supports_speculative_decoding: false,
            supports_embeddings: true,
            supports_tool_calling: false,
            supports_vision: false,
            cli_version: Some("mock".into()),
        })
    }

    async fn estimate_model_memory(&self, _identifier: &str) -> LmsResult<Option<u64>> {
        Ok(None)
    }
}
