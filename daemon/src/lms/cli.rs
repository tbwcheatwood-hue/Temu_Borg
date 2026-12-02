//! LM Studio `lms` CLI wrapper.
//!
//! Detects the local `lms` executable and executes lifecycle commands
//! (`load`, `unload`, `status`, `ls`). Output is parsed from the formats the
//! installed CLI actually prints: `ls --json` emits camelCase JSON, and
//! `status` has no JSON mode, so its text output is parsed.

use crate::lms::{LmsError, LmsModel, LmsResult, LmsStatus};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;

/// Upper bound on any single `lms` invocation that is not lifecycle work.
const CLI_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The `lms` CLI invocation handle.
pub struct LmsCli {
    cli_path: Option<PathBuf>,
    version: Option<String>,
}

impl LmsCli {
    /// Detect the `lms` executable on PATH and common install locations.
    pub fn detect() -> Self {
        let cli_path = which_lms();
        let version = cli_path.as_ref().and_then(|p| {
            std::process::Command::new(p)
                .arg("--version")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        });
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
            .ok_or(LmsError::LmsNotInstalled)
    }

    /// Run `lms status` and parse its text output (there is no `--json`).
    pub async fn status(&self) -> LmsResult<LmsStatus> {
        let output = self.run_cli_timeout(&["status"]).await?;
        let text = String::from_utf8_lossy(&output.stdout);
        // Some versions do print JSON; honour it when they do.
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(text.trim())
            && parsed.is_object() {
                return parse_status_json(&parsed);
            }
        parse_status_text(&text)
    }

    /// Run `lms ls --json` to enumerate models available on disk.
    pub async fn list_models(&self) -> LmsResult<Vec<LmsModel>> {
        let output = self.run_cli_timeout(&["ls", "--json"]).await?;
        let text = String::from_utf8_lossy(&output.stdout);
        let parsed: serde_json::Value = serde_json::from_str(text.trim())
            .map_err(|e| LmsError::CliError(format!("parsing `lms ls --json` output: {e}")))?;
        parse_ls_json(&parsed)
    }

    /// Load a model. Tries the requested GPU allocation, then plain `load`.
    pub async fn load_model(
        &self,
        identifier: &str,
        gpu_allocation: Option<&str>,
    ) -> LmsResult<()> {
        if !is_safe_model_key(identifier) {
            return Err(LmsError::ModelNotFound(identifier.to_string()));
        }
        let mut args = vec!["load", identifier];
        let gpu = gpu_allocation.unwrap_or("max");
        args.push("--gpu");
        args.push(gpu);
        match self.run_cli(&args).await {
            Ok(_) => Ok(()),
            Err(e) => {
                // Older CLIs reject `--gpu`; retry without it.
                match self.run_cli(&["load", identifier]).await {
                    Ok(_) => Ok(()),
                    Err(_) => Err(e),
                }
            }
        }
    }

    /// Unload a model.
    pub async fn unload_model(&self, identifier: &str) -> LmsResult<()> {
        if !is_safe_model_key(identifier) {
            return Err(LmsError::ModelNotFound(identifier.to_string()));
        }
        self.run_cli(&["unload", identifier]).await?;
        Ok(())
    }

    /// Execute `lms <args...>` and capture stdout/stderr. No timeout: callers
    /// bound lifecycle commands themselves so a slow model load is not cut off.
    async fn run_cli(&self, args: &[&str]) -> LmsResult<std::process::Output> {
        let cli = self.cli_path.as_ref().ok_or(LmsError::LmsNotInstalled)?;
        let mut cmd = Command::new(cli);
        cmd.args(args);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);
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

    async fn run_cli_timeout(&self, args: &[&str]) -> LmsResult<std::process::Output> {
        tokio::time::timeout(CLI_TIMEOUT, self.run_cli(args)).await.unwrap_or_else(|_| {
            Err(LmsError::CliError(format!(
                "lms {} did not finish within {}s",
                args.join(" "),
                CLI_TIMEOUT.as_secs()
            )))
        })
    }
}

/// A model key is passed as a single argv element. Refuse anything that could
/// be read as an option, and control characters.
fn is_safe_model_key(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with('-')
        && key
            .chars()
            .all(|c| c.is_ascii_graphic() || c == ' ')
}

/// True when `lms load --help` describes `--gpu` as an offload ratio.
/// A missing CLI or an unrecognized help text reports false.
pub fn gpu_offload_supported() -> bool {
    let Some(cli) = which_lms() else {
        return false;
    };
    let Ok(output) = std::process::Command::new(cli).args(["load", "--help"]).output() else {
        return false;
    };
    let text = format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    text.contains("offload ratio") || text.contains("offload-ratio")
}

/// Locate the `lms` executable.
fn which_lms() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            if dir.is_empty() {
                continue;
            }
            let p = Path::new(dir).join("lms");
            if is_executable_file(&p) {
                return Some(p);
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
    candidates.into_iter().find(|c| is_executable_file(c))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn str_field(value: &serde_json::Value, key: &str) -> Option<String> {
    value.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

/// Parse `lms status --json` style output.
fn parse_status_json(value: &serde_json::Value) -> LmsResult<LmsStatus> {
    let server_running = value
        .get("server_running")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let server_port = value.get("server_port").and_then(|v| v.as_u64()).map(|v| v as u16);
    let version = str_field(value, "version");
    let models_loaded = value
        .get("models_loaded")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|v| match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => str_field(other, "identifier")
                        .or_else(|| str_field(other, "model"))
                        .unwrap_or_default(),
                })
                .filter(|s| !s.is_empty())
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

/// Parse the text form of `lms status`:
///
/// ```text
/// Server: ON (port: 1234)
///
/// Loaded Models
///   · liquid/lfm2.5-1.2b - 1.25 GB
/// ```
fn parse_status_text(text: &str) -> LmsResult<LmsStatus> {
    let mut status = LmsStatus::default();
    let lower = text.to_lowercase();
    status.server_running = lower.contains("server: on") || lower.contains("server on");
    // "Server: ON (port: 1234)"
    status.server_port = text.lines().find_map(|l| {
        let rest = l.trim().strip_prefix("Server:")?;
        let after_open = &rest[rest.find('(')? + 1..];
        let digits: String = after_open
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(|c| c.is_ascii_digit())
            .collect();
        digits.parse().ok()
    });
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("· ") {
            let identifier = rest.split(" - ").next().unwrap_or(rest).trim();
            if !identifier.is_empty() {
                status.models_loaded.push(identifier.to_string());
            }
        }
    }
    Ok(status)
}

/// Parse `lms ls --json` (camelCase fields).
fn parse_ls_json(value: &serde_json::Value) -> LmsResult<Vec<LmsModel>> {
    let arr = value
        .as_array()
        .ok_or_else(|| LmsError::CliError("`lms ls --json` output is not a JSON array".into()))?;
    let mut out = Vec::new();
    for item in arr {
        // Only chat/LLM models are routable through /v1/chat/completions.
        let is_llm = item.get("type").and_then(|v| v.as_str()).is_none_or(|t| t == "llm");
        if !is_llm {
            continue;
        }
        out.push(LmsModel {
            identifier: str_field(item, "modelKey")
                .or_else(|| str_field(item, "identifier"))
                .unwrap_or_else(|| "unknown".into()),
            display_name: str_field(item, "displayName").or_else(|| str_field(item, "display_name")),
            architecture: str_field(item, "architecture"),
            parameter_count: str_field(item, "paramsString").or_else(|| str_field(item, "parameter_count")),
            quantization: item
                .get("quantization")
                .and_then(|q| q.get("name"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| str_field(item, "quantization")),
            context_length: item
                .get("maxContextLength")
                .or_else(|| item.get("context_length"))
                .and_then(|v| v.as_u64())
                .map(|v| v as u32),
            format: str_field(item, "format"),
            loaded: false,
            size_bytes: item
                .get("sizeBytes")
                .or_else(|| item.get("size_bytes"))
                .and_then(|v| v.as_u64()),
        });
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
    fn parse_status_text_lists_loaded_models() {
        let text = "Server: ON (port: 1234)\n\nLoaded Models\n  · liquid/lfm2.5-1.2b - 1.25 GB\n  · qwen/qwen3-30b-a3b - 18.6 GB\n";
        let s = parse_status_text(text).unwrap();
        assert!(s.server_running);
        assert_eq!(s.server_port, Some(1234));
        assert_eq!(s.models_loaded, vec!["liquid/lfm2.5-1.2b", "qwen/qwen3-30b-a3b"]);
    }

    #[test]
    fn parse_status_text_with_nothing_loaded() {
        let text = "Server: OFF\n";
        let s = parse_status_text(text).unwrap();
        assert!(!s.server_running);
        assert!(s.models_loaded.is_empty());
        assert_eq!(s.server_port, None);
    }

    #[test]
    fn parse_ls_json_camel_case() {
        let json = r#"[{"type":"llm","modelKey":"llama-3.1-8b","displayName":"Llama","quantization":{"name":"Q4_K_M","bits":4},"sizeBytes":4700000000,"maxContextLength":4096},{"type":"embedding","modelKey":"nomic"}]"#;
        let v: serde_json::Value = serde_json::from_str(json).unwrap();
        let models = parse_ls_json(&v).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].identifier, "llama-3.1-8b");
        assert_eq!(models[0].display_name.as_deref(), Some("Llama"));
        assert_eq!(models[0].size_bytes, Some(4700000000));
        assert_eq!(models[0].context_length, Some(4096));
    }

    #[test]
    fn model_keys_that_look_like_options_are_rejected() {
        assert!(is_safe_model_key("qwen/qwen3-30b-a3b"));
        assert!(!is_safe_model_key("--gpu"));
        assert!(!is_safe_model_key(""));
        assert!(!is_safe_model_key("a\nb"));
    }
}
