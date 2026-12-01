//! LM Studio local REST API client (`http://127.0.0.1:1234/v1`).
//!
//! Used only as the model-list fallback when the `lms` CLI cannot be run.
//! Inference proxying lives in `data::streaming`; lifecycle commands go
//! through the CLI.

use crate::lms::{LmsError, LmsModel, LmsResult};
use reqwest::Client;
use std::time::Duration;

const DEFAULT_BASE: &str = "http://127.0.0.1:1234";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// HTTP client for the LM Studio local API.
pub struct LmsRest {
    client: Client,
    base: String,
}

impl LmsRest {
    pub fn new(base: Option<&str>) -> Self {
        let base = base.unwrap_or(DEFAULT_BASE).trim_end_matches('/').to_string();
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .expect("building reqwest client");
        Self { client, base }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// GET `/v1/models`. Carries no size, quantization or load state, which is
    /// why the CLI listing is preferred.
    pub async fn list_models(&self) -> LmsResult<Vec<LmsModel>> {
        let url = format!("{}/v1/models", self.base);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| LmsError::Unavailable(format!("models request failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(LmsError::ApiError(resp.status().as_u16(), resp.text().await.unwrap_or_default()));
        }
        let value: serde_json::Value =
            resp.json().await.map_err(|e| LmsError::CliError(format!("parsing models response: {e}")))?;
        let data = value.get("data").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        Ok(data
            .iter()
            .map(|item| LmsModel {
                identifier: item.get("id").and_then(|v| v.as_str()).unwrap_or("unknown").to_string(),
                display_name: item.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()),
                ..Default::default()
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_trims_trailing_slash() {
        assert_eq!(LmsRest::new(None).base(), "http://127.0.0.1:1234");
        assert_eq!(LmsRest::new(Some("http://localhost:9999/")).base(), "http://localhost:9999");
    }
}
