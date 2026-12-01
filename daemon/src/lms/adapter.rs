//! Real LM Studio adapter combining the `lms` CLI (lifecycle) and the local
//! REST API (inference + model listing).

use crate::lms::cli::LmsCli;
use crate::lms::lms_trait::{
    BackendCapabilities, CompletionResponse, InferenceRequest, LmsAdapter, LmsError, LmsModel,
    LmsResult, LmsStatus, StreamChunk,
};
use crate::lms::rest::LmsRest;
use async_trait::async_trait;
use futures_util::Stream;

pub struct LmsAdapterImpl {
    cli: LmsCli,
    rest: LmsRest,
}

impl LmsAdapterImpl {
    pub fn new() -> Self {
        Self {
            cli: LmsCli::detect(),
            rest: LmsRest::new(None),
        }
    }

    pub fn cli(&self) -> &LmsCli {
        &self.cli
    }

    pub fn rest(&self) -> &LmsRest {
        &self.rest
    }
}

impl Default for LmsAdapterImpl {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl LmsAdapter for LmsAdapterImpl {
    async fn is_installed(&self) -> bool {
        self.cli.is_installed()
    }

    async fn status(&self) -> LmsResult<LmsStatus> {
        self.cli.status().await
    }

    async fn list_models(&self) -> LmsResult<Vec<LmsModel>> {
        // Prefer the version-stable REST API; fall back to the CLI.
        match self.rest.list_models().await {
            Ok(models) => Ok(models),
            Err(_) => self.cli.list_models().await,
        }
    }

    async fn load_model(
        &self,
        identifier: &str,
        gpu_allocation: Option<&str>,
    ) -> LmsResult<()> {
        self.cli.load_model(identifier, gpu_allocation).await
    }

    async fn unload_model(&self, identifier: &str) -> LmsResult<()> {
        self.cli.unload_model(identifier).await
    }

    async fn is_loaded(&self, identifier: &str) -> LmsResult<bool> {
        let status = self.cli.status().await?;
        Ok(status.models_loaded.iter().any(|m| m == identifier))
    }

    async fn chat_completion(&self, req: &InferenceRequest) -> LmsResult<CompletionResponse> {
        self.rest.chat_completion(req).await
    }

    async fn stream_chat_completion(
        &self,
        req: &InferenceRequest,
    ) -> LmsResult<Box<dyn Stream<Item = LmsResult<StreamChunk>> + Unpin + Send>> {
        self.rest.stream_chat_completion(req).await
    }

    async fn capabilities(&self) -> LmsResult<BackendCapabilities> {
        let cli_version = self.cli.version().await.ok();
        // LM Studio's standard headless REST API does not expose distributed
        // inference, speculative decoding, or pooled VRAM. These are marked
        // unavailable until a compatible backend adapter is integrated.
        Ok(BackendCapabilities {
            supports_distributed_inference: false,
            supports_speculative_decoding: false,
            supports_embeddings: true,
            supports_tool_calling: false,
            supports_vision: false,
            cli_version,
        })
    }

    async fn estimate_model_memory(&self, identifier: &str) -> LmsResult<Option<u64>> {
        for m in self.list_models().await? {
            if m.identifier == identifier {
                return Ok(m.size_bytes);
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_adapter_has_cli_and_rest() {
        let a = LmsAdapterImpl::default();
        assert!(a.rest().base().starts_with("http://"));
    }
}
