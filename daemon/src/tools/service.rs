//! Tool catalog, permission checks, and execution.
//!
//! Built-in file and command tools share one sandbox policy. MCP tools
//! discovered at startup are called through the MCP client. `qr_generate`
//! is on the operator API and in the interactive tool list.

use super::builtin::Builtin;
use super::capability::{CapabilityBook, Protocol};
use super::format::{ToolCall, ToolResult};
use super::registry::{Tool, ToolRegistry};
use super::sandbox::SandboxPolicy;
use super::schema;
use crate::capabilities;
use crate::config::ToolsConfig;
use crate::mcp::{McpHost, McpLaunch};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[derive(Clone, Debug)]
enum Exec {
    Builtin(Builtin),
    Mcp { server: String, tool: String },
}

#[derive(Clone, Debug)]
pub struct Limits {
    pub max_turns: usize,
    pub max_tool_calls: usize,
    pub max_identical: usize,
    pub max_format_retries: usize,
    pub max_output_tokens: u64,
}

pub type RegistryHook = Arc<dyn Fn(&str, bool) + Send + Sync>;

pub struct ToolService {
    registry: ToolRegistry,
    policy: SandboxPolicy,
    book: CapabilityBook,
    mcp: McpHost,
    http: reqwest::Client,
    config: ToolsConfig,
    executors: RwLock<HashMap<String, Exec>>,
    registry_hook: RwLock<Option<RegistryHook>>,
}

impl ToolService {
    pub async fn bootstrap(config: &ToolsConfig, data_dir: &Path) -> Self {
        let root = config
            .workspace
            .as_deref()
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| data_dir.join("agent-workspace"));
        let _ = std::fs::create_dir_all(&root);
        let overrides = config
            .capability_overrides
            .iter()
            .filter_map(|(model, mode)| Protocol::parse(mode).map(|protocol| (model.clone(), protocol)))
            .collect();
        let service = Self {
            registry: ToolRegistry::new(),
            policy: SandboxPolicy {
                root,
                denied: config.denied_permissions.clone(),
                command_timeout: Duration::from_secs(config.command_timeout_secs.max(1)),
                max_output: config.max_output_bytes.max(1024),
                max_write: config.max_write_bytes.max(1024),
                bwrap: config.bubblewrap,
                allow_host_shell: config.allow_host_shell,
            },
            book: CapabilityBook::load(&data_dir.join("tool-capabilities.json"), overrides),
            mcp: McpHost::new(),
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .build()
                .expect("tool http client"),
            config: config.clone(),
            executors: RwLock::new(HashMap::new()),
            registry_hook: RwLock::new(None),
        };
        for kind in [
            Builtin::ListDir,
            Builtin::ListFiles,
            Builtin::SearchCode,
            Builtin::ReadFile,
            Builtin::WriteFile,
            Builtin::EditFile,
            Builtin::DeleteFile,
            Builtin::RunCommand,
            Builtin::Qr,
        ] {
            service.install_builtin(kind);
        }
        for server in &config.mcp {
            let launch = McpLaunch {
                name: server.name.clone(),
                transport: server.transport.clone(),
                command: server.command.clone(),
                args: server.args.clone(),
                url: server.url.clone(),
                env: server.env.clone(),
            };
            match service.mcp.connect(&launch).await {
                Ok(tools) => service.install_mcp(&server.name, &tools),
                Err(error) => {
                    tracing::warn!(server = %server.name, error = %error, "MCP server was not connected");
                    service.mcp.registry.set_health(&server.name, false);
                }
            }
        }
        service
    }

    pub fn enabled(&self) -> bool {
        self.config.enabled
    }

    pub fn sandbox_policy(&self) -> SandboxPolicy {
        self.policy.clone()
    }

    pub fn list(&self) -> Vec<Tool> {
        self.registry.list()
    }

    pub fn config(&self) -> &ToolsConfig {
        &self.config
    }

    /// Returns `(tool, server_name)` pairs for all available local tools (MCP and built-in).
    pub fn mcp_tools_metadata(&self) -> Vec<(Tool, String)> {
        let executors = self.executors.read().unwrap();
        self.registry
            .list()
            .into_iter()
            .filter(|t| t.available)
            .map(|t| {
                let server = match executors.get(&t.name) {
                    Some(Exec::Mcp { server, .. }) => server.clone(),
                    _ => "builtin".to_string(),
                };
                (t, server)
            })
            .collect()
    }

    /// Execute a named tool directly with an explicit timeout (used by worker MCP host
    /// after allowlist/denylist, permission tier, and approval checks).
    pub async fn execute_with_timeout(
        &self,
        name: &str,
        args: Value,
        timeout: Duration,
    ) -> ToolResult {
        let canonical = if name == "qr" { Builtin::Qr.name() } else { name };
        let call = ToolCall::new("mcp-exec", canonical, args);
        let mut policy = self.policy.clone();
        policy.command_timeout = timeout;
        let fut = self.execute_inner(&policy, &call, timeout);
        match tokio::time::timeout(timeout, fut).await {
            Ok(result) => result,
            Err(_) => ToolResult {
                id: call.id,
                name: call.name,
                ok: false,
                output: format!("tool execution timed out after {}s", timeout.as_secs()),
            },
        }
    }

    pub fn tool_safety(&self, name: &str) -> crate::tools::registry::ToolSafety {
        self.registry
            .by_name(name)
            .map(|tool| tool.safety)
            .unwrap_or(crate::tools::registry::ToolSafety::ModerateRisk)
    }

    pub fn register(&self, tool: Tool) -> Result<(), String> {
        self.registry.register(tool)
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn book(&self) -> &CapabilityBook {
        &self.book
    }

    pub fn ollama_base(&self) -> &str {
        &self.config.ollama_base
    }

    pub fn openai_base(&self) -> Option<&str> {
        self.config.openai_base.as_deref().filter(|s| !s.is_empty())
    }

    pub fn limits(&self) -> Limits {
        Limits {
            max_turns: self.config.max_turns.max(1),
            max_tool_calls: self.config.max_tool_calls.max(1),
            max_identical: self.config.max_identical.max(2),
            max_format_retries: self.config.max_format_retries,
            max_output_tokens: self.config.max_output_tokens,
        }
    }

    pub fn workspace_root(&self) -> &Path {
        &self.policy.root
    }

    pub fn policy_for(&self, workspace: &Path) -> SandboxPolicy {
        let mut policy = self.policy.clone();
        policy.root = workspace.to_path_buf();
        policy
    }

    pub fn prepare_workspace(&self, child: Option<&str>) -> Result<PathBuf, String> {
        let root = self.policy.root.clone();
        let _ = std::fs::create_dir_all(&root);
        let Some(child) = child.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(root);
        };
        if child.contains("..") || child.starts_with('/') || child.contains('\0') {
            return Err("workspace must be a relative directory inside the tool workspace".into());
        }
        if !child.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/')) {
            return Err("workspace name contains unsupported characters".into());
        }
        let path = root.join(child);
        std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;
        let canon = std::fs::canonicalize(&path).map_err(|e| e.to_string())?;
        let root_canon = std::fs::canonicalize(&root).map_err(|e| e.to_string())?;
        if canon != root_canon && !canon.starts_with(&root_canon) {
            return Err("workspace escapes the tool root".into());
        }
        Ok(canon)
    }

    pub fn agent_definitions(&self) -> Vec<Tool> {
        self.registry
            .list()
            .into_iter()
            .filter(|tool| tool.available)
            .filter(|tool| capabilities::tool_allowed(&self.config.enabled_capabilities, &tool.name))
            .collect()
    }

    pub fn set_registry_hook(&self, hook: RegistryHook) {
        *self.registry_hook.write().unwrap() = Some(hook);
    }

    pub fn note_registry_capability(&self, model: &str, native: bool) {
        if let Some(hook) = self.registry_hook.read().unwrap().as_ref() {
            hook(model, native);
        }
    }

    pub async fn execute(&self, policy: &SandboxPolicy, call: &ToolCall) -> ToolResult {
        self.execute_inner(policy, call, policy.command_timeout).await
    }

    async fn execute_inner(&self, policy: &SandboxPolicy, call: &ToolCall, mcp_timeout: Duration) -> ToolResult {
        let Some(exec) = self.executors.read().unwrap().get(&call.name).cloned() else {
            return ToolResult {
                id: call.id.clone(),
                name: call.name.clone(),
                ok: false,
                output: format!("unknown tool `{}`", call.name),
            };
        };
        let definition = match &exec {
            Exec::Builtin(kind) => Some(kind.definition()),
            Exec::Mcp { .. } => self.registry.by_name(&call.name),
        };
        if let Some(definition) = definition.as_ref()
            && let Err(error) = schema::validate(&definition.parameters, &call.arguments)
        {
            return ToolResult { id: call.id.clone(), name: call.name.clone(), ok: false, output: error };
        }
        match exec {
            Exec::Builtin(kind) => super::builtin::run(kind, &call.id, &call.arguments, policy).await,
            Exec::Mcp { server, tool } => match self.mcp.call_with_timeout(&server, &tool, call.arguments.clone(), mcp_timeout).await {
                Ok(output) => ToolResult { id: call.id.clone(), name: call.name.clone(), ok: true, output },
                Err(output) => ToolResult { id: call.id.clone(), name: call.name.clone(), ok: false, output },
            },
        }
    }

    /// Operator API execution. `qr` keeps the historical id.
    pub async fn execute_named(&self, name: &str, args: Value) -> Result<ToolResult, String> {
        let name = if name == "qr" { Builtin::Qr.name() } else { name };
        let call = ToolCall::new("api", name, args);
        if self.executors.read().unwrap().get(name).is_none() {
            return Err(format!("unknown tool `{name}`"));
        }
        let safety = self.registry.by_name(name).map(|tool| tool.safety).unwrap_or(crate::tools::registry::ToolSafety::ModerateRisk);
        if !safety.admits_unattended() {
            return Ok(ToolResult {
                id: call.id,
                name: call.name,
                ok: false,
                output: format!("`{name}` is {safety:?} and is not available on the operator API"),
            });
        }
        Ok(self.execute(&self.policy, &call).await)
    }

    fn install_builtin(&self, kind: Builtin) {
        let tool = kind.definition();
        let name = tool.name.clone();
        let _ = self.registry.register(tool);
        self.executors.write().unwrap().insert(name, Exec::Builtin(kind));
    }

    fn install_mcp(&self, server: &str, tools: &[Value]) {
        for tool in tools {
            let Some(raw_name) = tool.get("name").and_then(|v| v.as_str()) else { continue };
            if !raw_name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                continue;
            }
            let name = format!("mcp_{server}_{raw_name}");
            let description = tool.get("description").and_then(|v| v.as_str()).unwrap_or("MCP tool");
            let parameters = tool.get("inputSchema").cloned().unwrap_or_else(|| serde_json::json!({"type":"object"}));
            let _ = self.registry.register(Tool {
                id: name.clone(),
                name: name.clone(),
                description: format!("{description} (MCP server {server})"),
                parameters,
                timeout_secs: 60,
                permissions: vec!["mcp".into()],
                available: true,
                safety: crate::tools::registry::ToolSafety::ModerateRisk,
                location: "local".into(),
            });
            self.executors.write().unwrap().insert(name, Exec::Mcp { server: server.into(), tool: raw_name.into() });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn operator_api_refuses_run_command() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/tool-api");
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = ToolsConfig {
            workspace: Some(dir.join("ws").display().to_string()),
            ..ToolsConfig::default()
        };
        config.mcp.clear();
        let service = ToolService::bootstrap(&config, &dir).await;
        let result = service.execute_named("run_command", serde_json::json!({"command": "echo hi"})).await.unwrap();
        assert!(!result.ok);
        assert!(result.output.contains("operator API"), "{}", result.output);
        let listed = service.execute_named("list_dir", serde_json::json!({"path": "."})).await.unwrap();
        assert!(listed.ok, "{}", listed.output);
    }
}
