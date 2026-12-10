//! Tool catalog, permission checks, and execution.
//!
//! Built-in file and command tools share one sandbox policy. MCP tools
//! discovered at startup are called through the MCP client. `qr_generate`
//! is on the operator API and in the interactive tool list.

use super::builtin::Builtin;
use super::capability::{CapabilityBook, Protocol};
use super::format::{ToolCall, ToolResult};
use super::registry::{Tool, ToolRegistry, ToolSafety};
use super::sandbox::SandboxPolicy;
use super::schema;
use crate::capabilities;
use crate::config::ToolsConfig;
use crate::mcp::lockdown::McpLockdown;
use crate::mcp::{McpHost, McpLaunch};
use crate::repo_memory::hub::RepoMemoryHub;
use crate::repo_memory::{SyncDirection, SyncError, SyncReport};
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

/// One-line summary of a sync run, shared by the REST route and the tool.
pub fn sync_detail(report: &SyncReport) -> String {
    format!(
        "exported {} imported {} updated {} conflicts {}",
        report.exported, report.imported, report.updated, report.conflicts
    )
}
/// Supplies the daemon's active workspace when a tool call omits one.
pub type WorkspaceProvider = Arc<dyn Fn() -> PathBuf + Send + Sync>;

/// Where a finished repo-memory sync is announced (swarm tail + trace span).
pub trait MemorySyncEvents: Send + Sync {
    /// `report` carries the real counts; `detail` is a one-line summary.
    fn published(&self, report: &SyncReport, direction: SyncDirection, detail: &str);
}

struct MemorySyncRuntime {
    hub: Arc<RepoMemoryHub>,
    workspace: WorkspaceProvider,
    events: Option<Arc<dyn MemorySyncEvents>>,
}

pub struct ToolService {
    registry: ToolRegistry,
    policy: SandboxPolicy,
    book: CapabilityBook,
    mcp: McpHost,
    http: reqwest::Client,
    config: ToolsConfig,
    executors: RwLock<HashMap<String, Exec>>,
    registry_hook: RwLock<Option<RegistryHook>>,
    memory_sync: RwLock<Option<MemorySyncRuntime>>,
    lockdown: RwLock<Option<McpLockdown>>,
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
            memory_sync: RwLock::new(None),
            lockdown: RwLock::new(None),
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
            Builtin::MemorySync,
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

    /// Share the operator's read-only kill switch with every tool path.
    pub fn attach_lockdown(&self, switch: McpLockdown) {
        *self.lockdown.write().unwrap() = Some(switch);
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

    /// Attach the repo-memory hub, the active-workspace lookup and the
    /// telemetry sink. Until this runs, `memory_sync` reports that it is not
    /// attached instead of touching files.
    pub fn attach_repo_memory(
        &self,
        hub: Arc<RepoMemoryHub>,
        workspace: WorkspaceProvider,
        events: Option<Arc<dyn MemorySyncEvents>>,
    ) {
        *self.memory_sync.write().unwrap() = Some(MemorySyncRuntime {
            hub,
            workspace,
            events,
        });
    }

    pub fn repo_memory(&self) -> Option<Arc<RepoMemoryHub>> {
        self.memory_sync
            .read()
            .unwrap()
            .as_ref()
            .map(|runtime| Arc::clone(&runtime.hub))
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
        let locked = self
            .lockdown
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(McpLockdown::is_engaged);
        if locked && !matches!(self.tool_safety(&call.name), ToolSafety::ReadOnly) {
            return ToolResult {
                id: call.id.clone(),
                name: call.name.clone(),
                ok: false,
                output: format!(
                    "tool '{}' is blocked by the swarm MCP lockdown; read-only tools and LLM inference are unaffected",
                    call.name
                ),
            };
        }
        if matches!(exec, Exec::Builtin(Builtin::MemorySync)) {
            return self.run_memory_sync(call).await;
        }
        match exec {
            Exec::Builtin(kind) => super::builtin::run(kind, &call.id, &call.arguments, policy).await,
            Exec::Mcp { server, tool } => match self.mcp.call_with_timeout(&server, &tool, call.arguments.clone(), mcp_timeout).await {
                Ok(output) => ToolResult { id: call.id.clone(), name: call.name.clone(), ok: true, output },
                Err(output) => ToolResult { id: call.id.clone(), name: call.name.clone(), ok: false, output },
            },
        }
    }

    /// `memory_sync`: real export/import through the hub, off the async worker
    /// threads because SQLite and file writes are blocking work.
    async fn run_memory_sync(&self, call: &ToolCall) -> ToolResult {
        let (hub, workspace_provider, events) = {
            let guard = self.memory_sync.read().unwrap();
            match guard.as_ref() {
                Some(runtime) => (
                    Arc::clone(&runtime.hub),
                    Arc::clone(&runtime.workspace),
                    runtime.events.as_ref().map(Arc::clone),
                ),
                None => {
                    return ToolResult {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        ok: false,
                        output: "repo memory is not attached to this node".into(),
                    };
                }
            }
        };
        let args = call.arguments.clone();
        let direction = match args.get("direction").and_then(|v| v.as_str()) {
            Some(raw) => match SyncDirection::parse(raw) {
                Some(direction) => direction,
                None => {
                    return ToolResult {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        ok: false,
                        output: format!("argument `direction` must be export, import or both (got {raw})"),
                    };
                }
            },
            None => SyncDirection::Both,
        };
        let include_agents_md = args.get("include_agents_md").and_then(|v| v.as_bool());
        let workspace = args
            .get("workspace")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| workspace_provider());
        let hub_for_task = Arc::clone(&hub);
        let workspace_for_task = workspace.clone();
        let joined = tokio::task::spawn_blocking(move || {
            if direction.writes_files() && hub_for_task.engine().is_locked() {
                return Err(SyncError::Locked);
            }
            hub_for_task.sync(&workspace_for_task, direction, include_agents_md)
        })
        .await;
        match joined {
            Ok(Ok(report)) => {
                let detail = sync_detail(&report);
                if let Some(events) = events.as_ref() {
                    events.published(&report, direction, &detail);
                }
                ToolResult {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    ok: true,
                    output: serde_json::to_string(&report).unwrap_or_else(|_| detail.clone()),
                }
            }
            Ok(Err(error)) => {
                let detail = format!("{}: {}", error.code(), error.message());
                if let Some(events) = events.as_ref() {
                    events.published(&SyncReport::default(), direction, &detail);
                }
                ToolResult {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    ok: false,
                    output: detail,
                }
            }
            Err(join_error) => ToolResult {
                id: call.id.clone(),
                name: call.name.clone(),
                ok: false,
                output: format!("repo memory sync task failed: {join_error}"),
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

    fn memory_record(workspace: &str) -> crate::store::MemoryRecord {
        let created = 1_790_000_000_000i64;
        crate::store::MemoryRecord {
            id: "mem_service_test".into(),
            workspace: workspace.into(),
            kind: "procedural".into(),
            title: "Build".into(),
            body: "cargo test before every commit".into(),
            tags: vec!["build".into()],
            pinned: false,
            content_hash: crate::store::MemoryRecord::compute_content_hash(
                "procedural",
                "Build",
                "cargo test before every commit",
                &["build".to_string()],
            ),
            last_synced_hash: None,
            last_synced_at: None,
            sync_source: "api".into(),
            created_at: created,
            updated_at: created,
        }
    }

    #[tokio::test]
    async fn memory_sync_writes_a_real_ledger_and_refuses_under_lockdown() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("repo");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = ToolsConfig {
            workspace: Some(workspace.display().to_string()),
            ..ToolsConfig::default()
        };
        config.mcp.clear();
        let service = ToolService::bootstrap(&config, dir.path()).await;

        let store = Arc::new(
            crate::store::Store::open(&dir.path().join("mem.db")).expect("store"),
        );
        let lockdown = Arc::new(crate::mcp::lockdown::McpLockdown::new());
        let hub = crate::repo_memory::hub::RepoMemoryHub::new(
            Arc::clone(&store),
            Arc::clone(&lockdown),
        );
        let ws_key = workspace.to_string_lossy().into_owned();
        store.upsert_memory(&memory_record(&ws_key)).expect("insert");
        let provider_root = workspace.clone();
        service.attach_repo_memory(
            hub,
            Arc::new(move || provider_root.clone()),
            None,
        );

        assert!(service
            .list()
            .iter()
            .any(|tool| tool.name == crate::repo_memory::SYNC_TOOL_NAME));
        let tier = crate::mcp::distributed::infer_permission_tier(
            crate::repo_memory::SYNC_TOOL_NAME,
            service.tool_safety(crate::repo_memory::SYNC_TOOL_NAME),
            None,
        );
        assert_eq!(tier, crate::mcp::distributed::PermissionTier::Mutating);

        let exported = service
            .execute_with_timeout(
                crate::repo_memory::SYNC_TOOL_NAME,
                serde_json::json!({"direction": "export"}),
                Duration::from_secs(30),
            )
            .await;
        assert!(exported.ok, "{}", exported.output);
        let report: crate::repo_memory::SyncReport =
            serde_json::from_str(&exported.output).expect("report json");
        assert_eq!(report.exported, 1);
        let ledger = workspace.join(".temu-borg/memory.md");
        let text = std::fs::read_to_string(&ledger).expect("ledger written");
        assert!(text.contains("### Build"), "{text}");
        assert!(text.contains("cargo test before every commit"));

        lockdown.set(true);
        let blocked = service
            .execute_with_timeout(
                crate::repo_memory::SYNC_TOOL_NAME,
                serde_json::json!({"direction": "both"}),
                Duration::from_secs(30),
            )
            .await;
        assert!(!blocked.ok);
        assert!(blocked.output.contains("memory_sync_locked"), "{}", blocked.output);

        let import_only = service
            .execute_with_timeout(
                crate::repo_memory::SYNC_TOOL_NAME,
                serde_json::json!({"direction": "import"}),
                Duration::from_secs(30),
            )
            .await;
        assert!(import_only.ok, "{}", import_only.output);

        let operator = service
            .execute_named(crate::repo_memory::SYNC_TOOL_NAME, serde_json::json!({}))
            .await
            .expect("named call");
        assert!(!operator.ok);
        assert!(operator.output.contains("operator API"));
    }

    #[tokio::test]
    async fn lockdown_blocks_writes_but_allows_reads() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = ToolsConfig::default();
        config.mcp.clear();
        let service = ToolService::bootstrap(&config, dir.path()).await;
        let switch = McpLockdown::new();
        service.attach_lockdown(switch.clone());
        switch.set(true);
        let policy = service.sandbox_policy();

        let write = crate::tools::format::ToolCall::new(
            "t1",
            "write_file",
            serde_json::json!({"path": "x.txt", "content": "x"}),
        );
        let blocked = service.execute(&policy, &write).await;
        assert!(!blocked.ok);
        assert!(blocked.output.contains("lockdown"), "{}", blocked.output);
        assert!(!dir.path().join("agent-workspace/x.txt").exists());

        let read = crate::tools::format::ToolCall::new(
            "t2",
            "read_file",
            serde_json::json!({"path": "missing.txt"}),
        );
        let allowed = service.execute(&policy, &read).await;
        assert!(!allowed.output.contains("lockdown"), "{}", allowed.output);
    }

    #[tokio::test]
    async fn memory_sync_without_a_hub_reports_it_instead_of_writing() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = ToolsConfig {
            workspace: Some(workspace.display().to_string()),
            ..ToolsConfig::default()
        };
        config.mcp.clear();
        let service = ToolService::bootstrap(&config, dir.path()).await;
        let result = service
            .execute_with_timeout(
                crate::repo_memory::SYNC_TOOL_NAME,
                serde_json::json!({}),
                Duration::from_secs(10),
            )
            .await;
        assert!(!result.ok);
        assert!(result.output.contains("not attached"), "{}", result.output);
        assert!(!workspace.join(".temu-borg").exists());
    }
}
