//! Real LM Studio adapter combining the `lms` CLI (lifecycle) and the local
//! REST API (inference + model listing).

use crate::lms::cli::LmsCli;
use crate::lms::lms_trait::{BackendCapabilities, LmsAdapter, LmsModel, LmsResult, LmsStatus};
use crate::lms::rest::LmsRest;
use async_trait::async_trait;

pub struct LmsAdapterImpl {
    cli: LmsCli,
    rest: LmsRest,
}

impl LmsAdapterImpl {
    pub fn new() -> Self {
        Self::with_base(None)
    }

    pub fn with_base(base: Option<&str>) -> Self {
        Self {
            cli: LmsCli::detect(),
            rest: LmsRest::new(base),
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
        if self.cli.is_installed() {
            return true;
        }
        self.rest.list_models().await.is_ok()
    }

    async fn status(&self) -> LmsResult<LmsStatus> {
        match self.cli.status().await {
            Ok(status) => Ok(status),
            Err(_) => {
                let models = self.rest.list_models().await?;
                Ok(LmsStatus {
                    server_running: true,
                    models_loaded: models.into_iter().map(|m| m.identifier).collect(),
                    ..Default::default()
                })
            }
        }
    }

    async fn list_models(&self) -> LmsResult<Vec<LmsModel>> {
        // Prefer the CLI: `ls --json` carries size, quantization and context
        // length, which the REST /v1/models list does not. Fall back to REST.
        match self.cli.list_models().await {
            Ok(models) => Ok(models),
            Err(_) => self.rest.list_models().await,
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
        let status = self.status().await?;
        Ok(status.models_loaded.iter().any(|m| m == identifier))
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
