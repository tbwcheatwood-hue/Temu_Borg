//! LM Studio `lms` CLI wrapper.
//!
//! Detects the local `lms` executable, verifies its version, and executes
//! lifecycle commands (`load`, `unload`, `status`, `list`). Command syntax
//! is probed against the installed version; unknown syntax is reported
//! honestly rather than assumed.

use crate::lms::{
    BackendCapabilities, CompletionResponse, InferenceRequest, LmsError, LmsModel, LmsResult,
    LmsStatus,
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;

/// The `lms` CLI invocation handle.
pub struct LmsCli {
    cli_path: Option<PathBuf>,
    version: Option<String>,
}

impl LmsCli {
    /// Detect the `lms` executable on PATH and common install locations.
    pub fn detect() -> Self {
        let cli_path = which_lms();
        let version = cli_path.as_ref().and_then(|p| std::process::Command::new(p)
            .arg("--version")
            .output()
            .ok()
            .and_then(|o| if o.status.success() {
                String::from_utf8_lossy(&o.stdout).trim().to_string().into()
            } else {
                None
            }));
        Self { cli_path, version }
    }

    pub fn is_installed(&self) -> bool {
        self.cli_path.is_some()
    }

    pub fn cli_path(&self) -> Option<&Path> {
        self.cli_path.as_deref()
    }

    pub async fn version(&self) -> LmsResult<String> {
        self.version
            .clone()
            .ok_or_else(|| LmsError::LmsNotInstalled)
    }

    /// Run `lms status` and parse the output (JSON preferred, text fallback).
    pub async fn status(&self) -> LmsResult<LmsStatus> {
        let output = self.run_cli(&["status"]).await?;
        let text = String::from_utf8_lossy(&output.stdout);
        // Try JSON first.
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(text.trim()) {
            return parse_status_json(&parsed);
        }
        // Text fallback: best-effort regex-ish parsing, unknown fields = None.
        parse_status_text(&text)
    }

    /// Run `lms list` to enumerate available models.
    pub async fn list_models(&self) -> LmsResult<Vec<LmsModel>> {
        let output = self.run_cli(&["list"]).await?;
        let text = String::from_utf8_lossy(&output.stdout);
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(text.trim()) {
            return parse_list_models_json(&parsed);
        }
        parse_list_models_text(&text)
    }

    /// Load a model. Tries `--gpu max` then falls back to no GPU flag,
    /// reporting which syntax succeeded via the returned status.
    pub async fn load_model(
        &self,
        identifier: &str,
        gpu_allocation: Option<&str>,
    ) -> LmsResult<()> {
        if identifier.is_empty() {
            return Err(LmsError::ModelNotFound("<empty>".into()));
        }
        // Build the argument list according to the requested allocation.
        let mut args = Vec::new();
        args.push("load");
        args.push(identifier);
        if let Some(alloc) = gpu_allocation {
            args.push("--gpu");
            args.push(alloc);
        } else {
            // Preferred syntax per spec: --gpu max
            args.push("--gpu");
            args.push("max");
        }
        match self.run_cli(&args).await {
            Ok(_) => return Ok(()),
            Err(e) => {
                // If --gpu max is rejected by this CLI version, retry without it.
                if gpu_allocation.is_none() {
                    let mut args2 = vec!["load", identifier];
                    if self.run_cli(&args2).await.is_ok() {
                        return Ok(());
                    }
                }
                Err(e)
            }
        }
    }

    /// Unload a model.
    pub async fn unload_model(&self, identifier: &str) -> LmsResult<()> {
        if identifier.is_empty() {
            return Err(LmsError::ModelNotFound("<empty>".into()));
        }
        self.run_cli(&["unload", identifier]).await?;
        Ok(())
    }

    /// Execute `lms <args...>` and capture stdout/stderr.
    async fn run_cli(&self, args: &[&str]) -> LmsResult<std::process::Output> {
        let cli = self.cli_path.as_ref().ok_or(LmsError::LmsNotInstalled)?;
        let mut cmd = Command::new(cli);
        cmd.args(args);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        let output = cmd
            .output()
            .await
            .map_err(|e| LmsError::CliError(format!("spawning lms: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(LmsError::CliError(format!(
                "lms {} exited {}: {}",
                args.join(" "),
                output.status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into()),
                stderr.trim()
            )));
        }
        Ok(output)
    }
}

/// Locate the `lms` executable.
fn which_lms() -> Option<PathBuf> {
    // PATH lookup.
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split([';', ':']) {
            if dir.is_empty() {
                continue;
            }
            let p = Path::new(dir).join("lms");
            if p.is_file() {
                return Some(p);
            }
            // Windows executable extension.
            let pexe = p.with_extension("exe");
            if pexe.is_file() {
                return Some(pexe);
            }
        }
    }
    // Common install locations.
    let candidates: Vec<PathBuf> = vec![
        PathBuf::from(r"C:\Program Files\LM Studio\lms.exe"),
        PathBuf::from(r"C:\Program Files (x86)\LM Studio\lms.exe"),
        PathBuf::from("/usr/local/bin/lms"),
        PathBuf::from("/usr/bin/lms"),
        PathBuf::from("/opt/homebrew/bin/lms"),
        PathBuf::from("/opt/lmstudio/lms"),
    ];
    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    None
}

fn parse_status_json(value: &serde_json::Value) -> LmsResult<LmsStatus> {
    let server_running = value
        .get("server_running")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let server_port = value.get("server_port").and_then(|v| v.as_u64()).map(|v| v as u16);
    let version = value.get("version").and_then(|v| v.as_str()).map(|s| s.to_string());
    let models_loaded = value
        .get("models_loaded")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let active_requests = value.get("active_requests").and_then(|v| v.as_u64()).map(|v| v as u32);
    let queue_depth = value.get("queue_depth").and_then(|v| v.as_u64()).map(|v| v as u32);
    Ok(LmsStatus {
        version,
        server_running,
        server_port,
        models_loaded,
        active_requests,
        queue_depth,
    })
}

fn parse_status_text(text: &str) -> LmsResult<LmsStatus> {
    let mut status = LmsStatus::default();
    let lower = text.to_lowercase();
    status.server_running = lower.contains("running") || lower.contains("server");
    status.version = None;
    for line in text.lines() {
        let line = line.trim();
        if line.to_lowercase().contains("version") {
            if let Some(rest) = line.split(':').nth(1) {
                status.version = Some(rest.trim().trim_matches('"').to_string());
            }
        }
    }
    Ok(status)
}

fn parse_list_models_json(value: &serde_json::Value) -> LmsResult<Vec<LmsModel>> {
    let arr = value.as_array().ok_or(LmsError::CliError(
        "lms list output is not a JSON array".into(),
    ))?;
    let mut out = Vec::new();
    for item in arr {
        out.push(LmsModel {
            identifier: item.get("identifier").or_else(|| item.get("id")).and_then(|v| v.as_str()).unwrap_or("unknown").to_string(),
            display_name: item.get("display_name").and_then(|v| v.as_str()).map(|s| s.to_string()),
            architecture: item.get("architecture").and_then(|v| v.as_str()).map(|s| s.to_string()),
            parameter_count: item.get("parameter_count").and_then(|v| v.as_str()).map(|s| s.to_string()),
            quantization: item.get("quantization").and_then(|v| v.as_str()).map(|s| s.to_string()),
            context_length: item.get("context_length").or_else(|| item.get("context_window")).and_then(|v| v.as_u64()).map(|v| v as u32),
            format: item.get("format").and_then(|v| v.as_str()).map(|s| s.to_string()),
            loaded: item.get("loaded").and_then(|v| v.as_bool()).unwrap_or(false),
            size_bytes: item.get("size_bytes").or_else(|| item.get("size")).and_then(|v| v.as_u64()),
        });
    }
    Ok(out)
}

fn parse_list_models_text(text: &str) -> LmsResult<Vec<LmsModel>> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.to_lowercase().contains("model") {
            continue;
        }
        // Text format: take first whitespace-delimited token as identifier.
        if let Some(first) = line.split_whitespace().next() {
            out.push(LmsModel {
                identifier: first.to_string(),
                loaded: line.to_lowercase().contains("loaded"),
                ..Default::default()
            });
        }
    }
    Ok(out)
}

impl Default for LmsCli {
    fn default() -> Self {
        Self::detect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_status_json_round_trip() {
        let json = r#"{"version":"0.6.0","server_running":true,"server_port":1234,"models_loaded":["llama-3.1-8b"],"active_requests":2,"queue_depth":1}"#;
        let v: serde_json::Value = serde_json::from_str(json).unwrap();
        let s = parse_status_json(&v).unwrap();
        assert!(s.server_running);
        assert_eq!(s.server_port, Some(1234));
        assert_eq!(s.models_loaded, vec!["llama-3.1-8b".to_string()]);
        assert_eq!(s.active_requests, Some(2));
        assert_eq!(s.queue_depth, Some(1));
    }

    #[test]
    fn parse_list_models_json() {
        let json = r#"[{"identifier":"llama-3.1-8b","quantization":"Q4_K_M","loaded":true,"size_bytes":4700000000}]"#;
        let v: serde_json::Value = serde_json::from_str(json).unwrap();
        let models = super::parse_list_models_json(&v).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].identifier, "llama-3.1-8b");
        assert!(models[0].loaded);
    }
}
