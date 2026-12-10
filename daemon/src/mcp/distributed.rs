//! Distributed MCP tool host and cross-node tool router.
//!
//! Each worker `lm-swarm` daemon exposes its local MCP and sandboxed tools at
//! `GET /api/mcp/tools` and `POST /api/mcp/execute`. The coordinator maintains
//! a swarm-wide tool registry mapping `node::tool` and capability-routed tool
//! names to their hosting Tailscale nodes, enforcing allowlists/denylists,
//! execution timeouts, safe output truncation, and approval hooks for mutating
//! or restricted tools.

use crate::control::SwarmControl;
use crate::control::swarm_broker::NodeClient;
use crate::identity::NodeId;
use crate::tools::ToolService;
use crate::tools::registry::ToolSafety;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

pub const DEFAULT_MCP_TIMEOUT_MS: u64 = 30_000;
pub const MAX_MCP_TIMEOUT_MS: u64 = 180_000;
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 32_768;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionTier {
    ReadOnly,
    Mutating,
    Restricted,
}

impl PermissionTier {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read_only" | "readonly" | "read-only" => Some(Self::ReadOnly),
            "mutating" | "write" => Some(Self::Mutating),
            "restricted" | "exec" | "admin" => Some(Self::Restricted),
            _ => None,
        }
    }

    pub fn requires_approval(self) -> bool {
        matches!(self, Self::Mutating | Self::Restricted)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Mutating => "mutating",
            Self::Restricted => "restricted",
        }
    }
}

impl std::fmt::Display for PermissionTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Infer a conservative permission tier from a tool's name and safety metadata.
pub fn infer_permission_tier(
    name: &str,
    safety: ToolSafety,
    configured: Option<&str>,
) -> PermissionTier {
    if let Some(raw) = configured
        && let Some(tier) = PermissionTier::parse(raw)
    {
        return tier;
    }
    let lower = name.to_ascii_lowercase();
    if lower.contains("run_command")
        || lower.contains("exec")
        || lower.contains("shell")
        || lower.contains("bash")
        || lower.contains("powershell")
        || lower.contains("delete")
        || lower.contains("remove")
        || lower.contains("kill")
        || safety == ToolSafety::HighRisk
        || safety == ToolSafety::Destructive
    {
        return PermissionTier::Restricted;
    }
    if lower.contains("write")
        || lower.contains("edit")
        || lower.contains("create")
        || lower.contains("mkdir")
        || lower.contains("update")
        || lower.contains("set_")
        || lower.contains("post")
        || lower.contains("put")
        || safety == ToolSafety::ModerateRisk
    {
        // Note: `mcp_echo` / read/list/get/search tools stay ReadOnly unless explicitly mutating.
        if lower.contains("read")
            || lower.contains("list")
            || lower.contains("get_")
            || lower.contains("search")
            || lower.contains("echo")
            || lower.contains("status")
            || lower.contains("inspect")
        {
            return PermissionTier::ReadOnly;
        }
        return PermissionTier::Mutating;
    }
    match safety {
        ToolSafety::ReadOnly | ToolSafety::LowRisk => PermissionTier::ReadOnly,
        ToolSafety::ModerateRisk => {
            if lower.contains("write") || lower.contains("edit") || lower.contains("put") {
                PermissionTier::Mutating
            } else {
                PermissionTier::ReadOnly
            }
        }
        ToolSafety::HighRisk | ToolSafety::Destructive => PermissionTier::Restricted,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdvertisedMcpTool {
    pub name: String,
    pub server: String,
    pub description: String,
    pub input_schema: Value,
    pub permission_tier: PermissionTier,
    pub node_id: String,
    pub node_name: String,
    pub os: String,
    #[serde(default)]
    pub roles: Vec<String>,
    /// External MCP upstream that serves this tool, when one does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpExecuteRequest {
    pub tool: String,
    #[serde(default)]
    pub args: Value,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub approved: bool,
    #[serde(default)]
    pub approval_id: Option<String>,
    #[serde(default)]
    pub caller_node_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpExecuteResult {
    pub ok: bool,
    pub status: String,
    pub exit_code: i32,
    pub output: String,
    pub truncated: bool,
    pub latency_ms: u64,
    pub node_id: String,
    pub tool: String,
    pub permission_tier: PermissionTier,
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Safely truncate output at UTF-8 char boundaries and append a clear marker.
pub fn truncate_output(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_string();
    out.push_str(&format!(
        "\n... [TRUNCATED: output exceeded {max_bytes} bytes]"
    ));
    (out, true)
}

fn pattern_matches(pattern: &str, tool: &str) -> bool {
    let p = pattern.trim();
    if p.is_empty() {
        return false;
    }
    if let Some(prefix) = p.strip_suffix('*') {
        tool.starts_with(prefix)
    } else {
        p == tool
    }
}

/// Enforce per-node allowlists and denylists. Denylist always wins; a non-empty
/// allowlist restricts execution to matching tool names or `prefix*` patterns.
pub fn is_tool_allowed(tool: &str, allowlist: &[String], denylist: &[String]) -> bool {
    if denylist.iter().any(|p| pattern_matches(p, tool)) {
        return false;
    }
    if allowlist.is_empty() {
        return true;
    }
    allowlist.iter().any(|p| pattern_matches(p, tool))
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingApprovalInfo {
    pub approval_id: String,
    pub tool: String,
    pub node_id: String,
    pub permission_tier: PermissionTier,
    pub args: Value,
}

struct PendingApproval {
    info: PendingApprovalInfo,
    tx: Option<oneshot::Sender<bool>>,
}

struct ApprovedGrant {
    tool: String,
    node_id: String,
    args_digest: String,
    expires_at: Instant,
}

const APPROVAL_GRANT_TTL: Duration = Duration::from_secs(300);

fn canonicalize_value(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let ordered: BTreeMap<String, Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), canonicalize_value(v)))
                .collect();
            let mut out = serde_json::Map::new();
            for (k, v) in ordered {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_value).collect()),
        other => other.clone(),
    }
}

/// Deterministic SHA-256 digest over canonicalized JSON arguments.
pub fn canonical_args_digest(args: &Value) -> String {
    let canonical = canonicalize_value(args);
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    hex::encode(hasher.finalize())
}

pub struct ApprovalBroker {
    pending: std::sync::Mutex<HashMap<String, PendingApproval>>,
    approved_grants: std::sync::Mutex<HashMap<String, ApprovedGrant>>,
    consumed_peer_grants: std::sync::Mutex<HashMap<String, Instant>>,
}

impl Default for ApprovalBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl ApprovalBroker {
    pub fn new() -> Self {
        Self {
            pending: std::sync::Mutex::new(HashMap::new()),
            approved_grants: std::sync::Mutex::new(HashMap::new()),
            consumed_peer_grants: std::sync::Mutex::new(HashMap::new()),
        }
    }

    pub fn request_approval(
        &self,
        tool: String,
        node_id: String,
        permission_tier: PermissionTier,
        args: Value,
    ) -> (String, oneshot::Receiver<bool>) {
        let approval_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        let info = PendingApprovalInfo {
            approval_id: approval_id.clone(),
            tool,
            node_id,
            permission_tier,
            args,
        };
        self.pending
            .lock()
            .unwrap()
            .insert(approval_id.clone(), PendingApproval { info, tx: Some(tx) });
        (approval_id, rx)
    }

    /// Create a stateless pending approval request (for direct HTTP calls without a stream waiter).
    pub fn create_pending_request(
        &self,
        tool: String,
        node_id: String,
        permission_tier: PermissionTier,
        args: Value,
    ) -> String {
        let approval_id = uuid::Uuid::new_v4().to_string();
        let info = PendingApprovalInfo {
            approval_id: approval_id.clone(),
            tool,
            node_id,
            permission_tier,
            args,
        };
        self.pending
            .lock()
            .unwrap()
            .insert(approval_id.clone(), PendingApproval { info, tx: None });
        approval_id
    }

    /// Mint a server-side single-use approval grant bound to `(tool, node_id, args)`.
    pub fn issue_internal_grant(&self, tool: String, node_id: String, args: &Value) -> String {
        let grant_id = uuid::Uuid::new_v4().to_string();
        let mut grants = self.approved_grants.lock().unwrap();
        let now = Instant::now();
        grants.retain(|_, g| g.expires_at > now);
        grants.insert(
            grant_id.clone(),
            ApprovedGrant {
                tool,
                node_id,
                args_digest: canonical_args_digest(args),
                expires_at: now + APPROVAL_GRANT_TTL,
            },
        );
        grant_id
    }

    pub fn resolve(&self, approval_id: &str, approved: bool) -> bool {
        if let Some(entry) = self.pending.lock().unwrap().remove(approval_id) {
            if approved {
                let mut grants = self.approved_grants.lock().unwrap();
                let now = Instant::now();
                grants.retain(|_, g| g.expires_at > now);
                grants.insert(
                    approval_id.to_string(),
                    ApprovedGrant {
                        tool: entry.info.tool,
                        node_id: entry.info.node_id,
                        args_digest: canonical_args_digest(&entry.info.args),
                        expires_at: now + APPROVAL_GRANT_TTL,
                    },
                );
            }
            if let Some(tx) = entry.tx {
                let _ = tx.send(approved);
            }
            true
        } else {
            false
        }
    }

    /// Atomically verify and consume a single-use server-approved grant bound to `(tool, node_id, args)`.
    pub fn consume_approved_grant(
        &self,
        approval_id: &str,
        tool: &str,
        node_id: &str,
        args: &Value,
    ) -> bool {
        let mut grants = self.approved_grants.lock().unwrap();
        let now = Instant::now();
        grants.retain(|_, g| g.expires_at > now);
        let Some(grant) = grants.get(approval_id) else {
            return false;
        };
        let digest = canonical_args_digest(args);
        if grant.tool != tool
            || grant.node_id != node_id
            || grant.args_digest != digest
            || grant.expires_at <= now
        {
            return false;
        }
        let _ = grants.remove(approval_id);
        true
    }

    /// Record a signed-peer approval grant as single-use so replaying the same `approval_id` fails.
    pub fn consume_peer_grant_once(&self, approval_id: &str, tool: &str, args: &Value) -> bool {
        let trimmed = approval_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        let digest = canonical_args_digest(args);
        let key = format!("{trimmed}:{tool}:{digest}");
        let mut seen = self.consumed_peer_grants.lock().unwrap();
        let now = Instant::now();
        seen.retain(|_, exp| *exp > now);
        // Reject any reuse of `approval_id` even if tool or args were altered.
        let prefix = format!("{trimmed}:");
        if seen.keys().any(|k| k.starts_with(&prefix)) {
            return false;
        }
        seen.insert(key, now + APPROVAL_GRANT_TTL);
        true
    }

    pub fn list_pending(&self) -> Vec<PendingApprovalInfo> {
        self.pending
            .lock()
            .unwrap()
            .values()
            .map(|p| p.info.clone())
            .collect()
    }
}

/// Swarm-wide MCP tool registry and execution router.
/// Consecutive-failure state for one MCP server's breaker.
#[derive(Debug, Default)]
struct ServerBreaker {
    failures: u32,
    open_until: Option<Instant>,
}

pub struct SwarmToolRouter {
    swarm: Arc<SwarmControl>,
    tools: Arc<ToolService>,
    node_client: Arc<NodeClient>,
    remote_catalog: RwLock<HashMap<NodeId, Vec<AdvertisedMcpTool>>>,
    pub approvals: Arc<ApprovalBroker>,
    tail_hub: Arc<crate::ide::tail::SwarmTailHub>,
    /// Swarm-wide read-only kill switch for state-changing MCP tools.
    lockdown: crate::mcp::lockdown::McpLockdown,
    /// Per-server circuit breaker, so a dead external MCP server fails fast.
    breakers: RwLock<HashMap<String, ServerBreaker>>,
    /// Cached `tools/list` catalogs that honor `ttlMs`. Absent until attached.
    catalog: RwLock<Option<Arc<crate::mcp::catalog::CatalogCache>>>,
    /// Configured external MCP upstreams. Absent until the daemon attaches it.
    upstreams: RwLock<Option<Arc<crate::mcp::upstreams::manager::UpstreamManager>>>,
}

impl SwarmToolRouter {
    pub fn new(
        swarm: Arc<SwarmControl>,
        tools: Arc<ToolService>,
        node_client: Arc<NodeClient>,
    ) -> Self {
        Self {
            swarm,
            tools,
            node_client,
            remote_catalog: RwLock::new(HashMap::new()),
            approvals: Arc::new(ApprovalBroker::new()),
            tail_hub: Arc::new(crate::ide::tail::SwarmTailHub::new()),
            lockdown: crate::mcp::lockdown::McpLockdown::new(),
            breakers: RwLock::new(HashMap::new()),
            catalog: RwLock::new(None),
            upstreams: RwLock::new(None),
        }
    }

    /// Attach the external upstream manager. Without it, no upstream tools
    /// are advertised and no upstream call can route.
    pub fn set_upstreams(
        &self,
        manager: Arc<crate::mcp::upstreams::manager::UpstreamManager>,
    ) {
        *self.upstreams.write().unwrap() = Some(manager);
    }

    pub fn upstreams(
        &self,
    ) -> Option<Arc<crate::mcp::upstreams::manager::UpstreamManager>> {
        self.upstreams.read().unwrap().clone()
    }

    /// Attach the shared catalog cache. Without it, catalogs are not cached.
    pub fn set_catalog(&self, cache: Arc<crate::mcp::catalog::CatalogCache>) {
        *self.catalog.write().unwrap() = Some(cache);
    }

    pub fn tail_hub(&self) -> Arc<crate::ide::tail::SwarmTailHub> {
        Arc::clone(&self.tail_hub)
    }

    pub fn lockdown(&self) -> &crate::mcp::lockdown::McpLockdown {
        &self.lockdown
    }

    /// A clone that shares this router's switch, for subsystems outside the
    /// MCP host (repo-memory sync checks it before writing files).
    pub fn lockdown_handle(&self) -> crate::mcp::lockdown::McpLockdown {
        self.lockdown.clone()
    }

    pub fn set_lockdown(&self, engaged: bool) -> bool {
        self.lockdown.set(engaged)
    }

    /// `(failure threshold, cooldown)` for one server, from config or defaults.
    fn breaker_policy(&self, server: &str) -> (u32, Duration) {
        let cfg = self.tools.config().mcp.iter().find(|m| m.name == server);
        let threshold = cfg.and_then(|m| m.breaker_failures).unwrap_or(3).max(1);
        let cooldown = Duration::from_secs(
            cfg.and_then(|m| m.breaker_cooldown_secs)
                .unwrap_or(30)
                .max(1),
        );
        (threshold, cooldown)
    }

    fn breaker_is_open(&self, server: &str) -> bool {
        let breakers = self.breakers.read().unwrap();
        breakers
            .get(server)
            .and_then(|b| b.open_until)
            .is_some_and(|until| until > Instant::now())
    }

    fn record_server_result(&self, server: &str, ok: bool) {
        let (threshold, cooldown) = self.breaker_policy(server);
        let mut breakers = self.breakers.write().unwrap();
        let entry = breakers.entry(server.to_string()).or_default();
        let now = Instant::now();
        if ok {
            entry.failures = 0;
            entry.open_until = None;
            return;
        }
        entry.failures = entry.failures.saturating_add(1);
        if entry.open_until.is_some_and(|until| until <= now) {
            // A trial call after the cooldown failed; open again at once.
            entry.open_until = Some(now + cooldown);
            return;
        }
        if entry.failures >= threshold {
            entry.open_until = Some(now + cooldown);
            tracing::warn!(
                server,
                failures = entry.failures,
                cooldown_secs = cooldown.as_secs(),
                "MCP server circuit breaker opened"
            );
        }
    }

    fn configured_tier(&self, server: &str, tool_name: &str) -> Option<String> {
        let cfg = self.tools.config();
        let mcp = cfg.mcp.iter().find(|m| m.name == server)?;
        // An external HTTP/SSE MCP server is pinned read-only: a remote server
        // can never widen this swarm's permission surface, whatever it claims.
        if mcp.external {
            return Some(
                crate::mcp::distributed::PermissionTier::ReadOnly
                    .as_str()
                    .to_string(),
            );
        }
        let raw_tool = tool_name
            .strip_prefix(&format!("mcp_{server}_"))
            .unwrap_or(tool_name);
        mcp.tool_tiers
            .get(tool_name)
            .or_else(|| mcp.tool_tiers.get(raw_tool))
            .cloned()
            .or_else(|| mcp.permission_tier.clone())
    }

    fn max_output_for_tool(&self, server: &str) -> usize {
        self.tools
            .config()
            .mcp
            .iter()
            .find(|m| m.name == server)
            .and_then(|m| m.max_output_bytes)
            .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES)
    }

    fn default_timeout_ms_for_tool(&self, server: &str) -> u64 {
        self.tools
            .config()
            .mcp
            .iter()
            .find(|m| m.name == server)
            .and_then(|m| m.timeout_secs)
            .map(|s| s.saturating_mul(1000))
            .unwrap_or(DEFAULT_MCP_TIMEOUT_MS)
    }

    /// Tools hosted locally on this worker node (filtered by local allowlist/denylist).
    pub fn local_tools(&self) -> Vec<AdvertisedMcpTool> {
        let self_id = self.swarm.identity();
        let self_info = self.swarm.node_info(&self_id);
        let node_name = self_info
            .as_ref()
            .map(|n| n.name.clone())
            .unwrap_or_else(|| self.swarm.config().node.name.clone());
        let os = self_info
            .as_ref()
            .map(|n| n.os.clone())
            .unwrap_or_else(|| std::env::consts::OS.to_string());
        let roles = self_info
            .as_ref()
            .map(|n| n.roles.clone())
            .unwrap_or_default();
        let allowlist = self_info
            .as_ref()
            .map(|n| n.mcp_allowlist.clone())
            .unwrap_or_default();
        let denylist = self_info
            .as_ref()
            .map(|n| n.mcp_denylist.clone())
            .unwrap_or_default();

        let mut out: Vec<AdvertisedMcpTool> = self
            .tools
            .mcp_tools_metadata()
            .into_iter()
            .filter(|(t, _)| is_tool_allowed(&t.name, &allowlist, &denylist))
            .map(|(t, server)| {
                let tier_cfg = self.configured_tier(&server, &t.name);
                let permission_tier = infer_permission_tier(&t.name, t.safety, tier_cfg.as_deref());
                AdvertisedMcpTool {
                    name: t.name,
                    server,
                    description: t.description,
                    input_schema: t.parameters,
                    permission_tier,
                    node_id: self_id.to_hex(),
                    node_name: node_name.clone(),
                    os: os.clone(),
                    roles: roles.clone(),
                    upstream: None,
                }
            })
            .collect();
        if let Some(manager) = self.upstreams() {
            self.drain_upstream_events(&manager);
            for tool in manager.tools() {
                if !is_tool_allowed(&tool.name, &allowlist, &denylist) {
                    continue;
                }
                let permission_tier = PermissionTier::parse(&tool.tier)
                    .unwrap_or(PermissionTier::Restricted);
                out.push(AdvertisedMcpTool {
                    name: tool.name,
                    server: tool.upstream.clone(),
                    description: tool.description,
                    input_schema: tool.input_schema,
                    permission_tier,
                    node_id: self_id.to_hex(),
                    node_name: node_name.clone(),
                    os: os.clone(),
                    roles: roles.clone(),
                    upstream: Some(tool.upstream),
                });
            }
        }
        out
    }

    /// Publish upstream recovery transitions once, on the next catalog read.
    fn drain_upstream_events(
        &self,
        manager: &crate::mcp::upstreams::manager::UpstreamManager,
    ) {
        for event in manager.take_events() {
            let self_hex = self.swarm.identity().to_hex();
            self.tail_hub.publish(crate::ide::tail::SwarmTailEvent {
                seq: 0,
                timestamp_ms: 0,
                kind: "upstream_recovery".into(),
                source_node: event.upstream.clone(),
                target_node: self_hex.chars().take(8).collect(),
                target_node_id: Some(self_hex),
                traffic_type: Some("mcp_upstream".into()),
                status: "recovered".into(),
                message: Some(event.message),
                upstream: Some(event.upstream),
                ..Default::default()
            });
        }
    }

    /// Record advertised MCP tools received from a remote peer's status or identity endpoint.
    pub fn update_peer_tools(&self, node_id: NodeId, mut tools: Vec<AdvertisedMcpTool>) {
        let node_hex = node_id.to_hex();
        let info = self.swarm.node_info(&node_id);
        for t in &mut tools {
            t.node_id = node_hex.clone();
            if let Some(ref n) = info {
                if t.node_name.is_empty() {
                    t.node_name = n.name.clone();
                }
                if t.os.is_empty() {
                    t.os = n.os.clone();
                }
                t.roles = n.roles.clone();
            }
        }
        if let Some(cache) = self.catalog.read().unwrap().clone() {
            let key = crate::mcp::catalog::CatalogCache::key_for_worker(&node_hex);
            cache.put(&key, tools.clone(), &crate::mcp::catalog::CatalogHints::default());
        }
        self.remote_catalog.write().unwrap().insert(node_id, tools);
    }

    pub fn tools_for_node(&self, node_id: &NodeId) -> Vec<AdvertisedMcpTool> {
        if *node_id == self.swarm.identity() {
            return self.local_tools();
        }
        if let Some(cache) = self.catalog.read().unwrap().clone() {
            let key = crate::mcp::catalog::CatalogCache::key_for_worker(&node_id.to_hex());
            if let Some(cached) = cache.get(&key)
                && !cached.is_empty()
            {
                return cached.as_ref().clone();
            }
        }
        if let Some(list) = self.remote_catalog.read().unwrap().get(node_id).cloned()
            && !list.is_empty()
        {
            return list;
        }
        self.swarm
            .node_info(node_id)
            .map(|n| n.mcp_tools)
            .unwrap_or_default()
    }

    /// All tools currently advertised across local + online, non-draining remote peers.
    pub fn all_tools(&self) -> Vec<AdvertisedMcpTool> {
        let mut out = Vec::new();
        let self_id = self.swarm.identity();
        if self.swarm.execution_ready(&self_id) {
            out.extend(self.local_tools());
        }
        let remote = self.remote_catalog.read().unwrap();
        for info in self.swarm.all_nodes() {
            if info.node_id == self_id || !self.swarm.execution_ready(&info.node_id) {
                continue;
            }
            let tools = remote
                .get(&info.node_id)
                .filter(|v| !v.is_empty())
                .unwrap_or(&info.mcp_tools);
            for t in tools {
                if is_tool_allowed(&t.name, &info.mcp_allowlist, &info.mcp_denylist) {
                    out.push(t.clone());
                }
            }
        }
        out
    }

    /// Resolve a `node::tool` reference or plain `tool` name with optional OS/role hints.
    pub fn resolve_target(
        &self,
        tool_ref: &str,
        os_hint: Option<&str>,
        role_hint: Option<&str>,
    ) -> Result<(NodeId, String, PermissionTier), String> {
        let catalog = self.all_tools();
        if let Some((node_sel, tool_name)) = tool_ref.split_once("::") {
            let sel = node_sel.trim();
            let tool_name = tool_name.trim();
            let target_node = self
                .swarm
                .all_nodes()
                .into_iter()
                .find(|n| {
                    n.node_id.to_hex() == sel
                        || n.node_id.to_hex().starts_with(sel)
                        || n.name.eq_ignore_ascii_case(sel)
                        || (!n.hostname.is_empty() && n.hostname.eq_ignore_ascii_case(sel))
                })
                .ok_or_else(|| format!("unknown node '{sel}' in tool reference '{tool_ref}'"))?;
            if !self.swarm.execution_ready(&target_node.node_id) {
                return Err(format!(
                    "node '{}' is {} and cannot execute MCP tool '{}'",
                    target_node.name,
                    target_node.operational_state(),
                    tool_name
                ));
            }
            let tier = catalog
                .iter()
                .find(|t| t.node_id == target_node.node_id.to_hex() && t.name == tool_name)
                .map(|t| t.permission_tier)
                .ok_or_else(|| {
                    format!(
                        "tool '{}' is not available on node '{}'",
                        tool_name, target_node.name
                    )
                })?;
            return Ok((target_node.node_id, tool_name.to_string(), tier));
        }

        let tool_name = tool_ref.trim();
        let mut matches: Vec<&AdvertisedMcpTool> = catalog
            .iter()
            .filter(|t| t.name == tool_name)
            .filter(|t| os_hint.is_none_or(|os| t.os.eq_ignore_ascii_case(os)))
            .filter(|t| {
                role_hint.is_none_or(|role| t.roles.iter().any(|r| r.eq_ignore_ascii_case(role)))
            })
            .collect();

        if matches.is_empty() && (os_hint.is_some() || role_hint.is_some()) {
            return Err(format!(
                "no online non-draining node satisfies tool '{tool_name}' with os={os_hint:?} role={role_hint:?}"
            ));
        }

        if matches.is_empty() {
            return Err(format!(
                "tool '{tool_name}' not found on any active swarm node"
            ));
        }

        // Prefer local node if equal, otherwise first healthy match.
        let self_hex = self.swarm.identity().to_hex();
        matches.sort_by_key(|t| t.node_id != self_hex);
        let chosen = matches[0];
        let node_id = NodeId::try_from(chosen.node_id.as_str())
            .map_err(|e| format!("invalid node id in catalog: {e}"))?;
        Ok((node_id, chosen.name.clone(), chosen.permission_tier))
    }

    /// Execute a tool locally on this worker node with allowlist/denylist,
    /// schema validation, server-side approval enforcement, timeout, and output truncation.
    ///
    /// Raw client `approved: true` flags without a verified server-issued
    /// `approval_id` are never trusted for `mutating` / `restricted` tools.
    pub async fn execute_local(
        &self,
        req: McpExecuteRequest,
        trusted_signed_peer: bool,
    ) -> McpExecuteResult {
        let started = Instant::now();
        let self_id = self.swarm.identity();
        let self_hex = self_id.to_hex();
        let self_info = self.swarm.node_info(&self_id);
        if self_info
            .as_ref()
            .is_some_and(|n| n.draining || !n.accepting_workloads || n.suspended)
        {
            return McpExecuteResult {
                ok: false,
                status: "draining".into(),
                exit_code: 503,
                output: "node is draining or paused and cannot accept new MCP tool calls".into(),
                truncated: false,
                latency_ms: started.elapsed().as_millis() as u64,
                node_id: self_hex,
                tool: req.tool,
                permission_tier: PermissionTier::ReadOnly,
                approval_id: None,
            };
        }
        let allowlist = self_info
            .as_ref()
            .map(|n| n.mcp_allowlist.clone())
            .unwrap_or_default();
        let denylist = self_info
            .as_ref()
            .map(|n| n.mcp_denylist.clone())
            .unwrap_or_default();

        // External upstream tools route before the local tool registry: their
        // names are namespaced, so a built-in can never shadow one.
        if let Some(manager) = self.upstreams() {
            if let Some(advert) = manager.tool(&req.tool) {
                return self
                    .execute_upstream(
                        manager,
                        advert,
                        req,
                        trusted_signed_peer,
                        &allowlist,
                        &denylist,
                        started,
                    )
                    .await;
            }
            if manager.is_denied(&req.tool) {
                return McpExecuteResult {
                    ok: false,
                    status: "denied_by_policy".into(),
                    exit_code: 403,
                    output: format!(
                        "tool '{}' is blocked by its external MCP upstream policy",
                        req.tool
                    ),
                    truncated: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    node_id: self_hex,
                    tool: req.tool,
                    permission_tier: PermissionTier::Restricted,
                    approval_id: None,
                };
            }
        }

        let meta = self
            .tools
            .mcp_tools_metadata()
            .into_iter()
            .find(|(t, _)| t.name == req.tool || (req.tool == "qr" && t.name == "qr_generate"));

        let Some((tool_def, server)) = meta else {
            return McpExecuteResult {
                ok: false,
                status: "not_found".into(),
                exit_code: 404,
                output: format!("unknown tool '{}'", req.tool),
                truncated: false,
                latency_ms: started.elapsed().as_millis() as u64,
                node_id: self_hex,
                tool: req.tool,
                permission_tier: PermissionTier::ReadOnly,
                approval_id: None,
            };
        };

        let tier_cfg = self.configured_tier(&server, &tool_def.name);
        let tier = infer_permission_tier(&tool_def.name, tool_def.safety, tier_cfg.as_deref());

        // Global read-only kill switch: state-changing tiers stop at once,
        // read-only tools keep working.
        if crate::mcp::lockdown::blocks(tier) && self.lockdown.is_engaged() {
            let rejection = crate::mcp::lockdown::rejection(&tool_def.name, tier);
            return McpExecuteResult {
                ok: false,
                status: rejection.status.to_string(),
                exit_code: rejection.exit_code,
                output: rejection.message,
                truncated: false,
                latency_ms: started.elapsed().as_millis() as u64,
                node_id: self_hex,
                tool: tool_def.name,
                permission_tier: tier,
                approval_id: None,
            };
        }

        // A dead external MCP server must fail fast, not stall every call.
        if server != "builtin" && self.breaker_is_open(&server) {
            return McpExecuteResult {
                ok: false,
                status: "circuit_open".into(),
                exit_code: 503,
                output: format!(
                    "MCP server '{server}' failed repeatedly; its circuit breaker is open"
                ),
                truncated: false,
                latency_ms: started.elapsed().as_millis() as u64,
                node_id: self_hex,
                tool: tool_def.name,
                permission_tier: tier,
                approval_id: None,
            };
        }

        if !is_tool_allowed(&tool_def.name, &allowlist, &denylist) {
            return McpExecuteResult {
                ok: false,
                status: "denied_by_policy".into(),
                exit_code: 403,
                output: format!(
                    "tool '{}' is blocked by this node's MCP allowlist/denylist",
                    tool_def.name
                ),
                truncated: false,
                latency_ms: started.elapsed().as_millis() as u64,
                node_id: self_hex,
                tool: tool_def.name,
                permission_tier: tier,
                approval_id: None,
            };
        }

        if let Err(err) = crate::tools::schema::validate(&tool_def.parameters, &req.args) {
            return McpExecuteResult {
                ok: false,
                status: "invalid_args".into(),
                exit_code: 400,
                output: format!("invalid arguments for '{}': {err}", tool_def.name),
                truncated: false,
                latency_ms: started.elapsed().as_millis() as u64,
                node_id: self_hex,
                tool: tool_def.name,
                permission_tier: tier,
                approval_id: None,
            };
        }

        if tier.requires_approval() {
            let local_grant_ok = req.approval_id.as_deref().is_some_and(|id| {
                self.approvals
                    .consume_approved_grant(id, &tool_def.name, &self_hex, &req.args)
            });
            let peer_grant_ok = trusted_signed_peer
                && req.approved
                && req.approval_id.as_deref().is_some_and(|id| {
                    self.approvals
                        .consume_peer_grant_once(id, &tool_def.name, &req.args)
                });
            if !(local_grant_ok || peer_grant_ok) {
                let approval_id = self.approvals.create_pending_request(
                    tool_def.name.clone(),
                    self_hex.clone(),
                    tier,
                    req.args.clone(),
                );
                return McpExecuteResult {
                    ok: false,
                    status: "approval_required".into(),
                    exit_code: 403,
                    output: format!(
                        "tool '{}' has permission tier '{}' and requires server-approved approval_id '{}'",
                        tool_def.name, tier, approval_id
                    ),
                    truncated: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    node_id: self_hex,
                    tool: tool_def.name,
                    permission_tier: tier,
                    approval_id: Some(approval_id),
                };
            }
        }

        let timeout_ms = req
            .timeout_ms
            .unwrap_or_else(|| self.default_timeout_ms_for_tool(&server))
            .clamp(100, MAX_MCP_TIMEOUT_MS);
        let max_bytes = self.max_output_for_tool(&server);
        let self_name = self_info
            .as_ref()
            .map(|n| n.name.clone())
            .unwrap_or_else(|| self_hex[..8.min(self_hex.len())].to_string());
        let caller_id_hex = req
            .caller_node_id
            .as_deref()
            .filter(|cid| NodeId::try_from(*cid).is_ok())
            .map(str::to_string)
            .unwrap_or_else(|| self_hex.clone());
        let caller_label = req
            .caller_node_id
            .as_deref()
            .and_then(|cid| {
                NodeId::try_from(cid)
                    .ok()
                    .and_then(|nid| self.swarm.node_info(&nid))
                    .map(|n| n.name)
            })
            .unwrap_or_else(|| self_name.clone());
        self.tail_hub.publish(crate::ide::tail::SwarmTailEvent {
            seq: 0,
            timestamp_ms: 0,
            kind: "mcp_dispatch".into(),
            source_node: caller_label.clone(),
            target_node: self_name.clone(),
            source_node_id: Some(caller_id_hex.clone()),
            target_node_id: Some(self_hex.clone()),
            traffic_type: Some("mcp_call".into()),
            model: None,
            tool_name: Some(tool_def.name.clone()),
            tool: Some(tool_def.name.clone()),
            stage_id: None,
            run_id: None,
            status: "running".into(),
            exit_code: None,
            latency_ms: None,
            stdout: None,
            stderr: None,
            message: Some(format!("executing {}", tool_def.name)),
            ..Default::default()
        });
        let res = self
            .tools
            .execute_with_timeout(&tool_def.name, req.args, Duration::from_millis(timeout_ms))
            .await;
        self.record_server_result(&server, res.ok);
        let (output, truncated) = truncate_output(&res.output, max_bytes);
        let latency_ms = started.elapsed().as_millis() as u64;
        let exit_code = if res.ok { 0 } else { 1 };
        let status = if res.ok {
            "ok".to_string()
        } else {
            "error".to_string()
        };
        self.tail_hub.publish(crate::ide::tail::SwarmTailEvent {
            seq: 0,
            timestamp_ms: 0,
            kind: "mcp_result".into(),
            source_node: self_name.clone(),
            target_node: caller_label,
            source_node_id: Some(self_hex.clone()),
            target_node_id: Some(caller_id_hex),
            traffic_type: Some("mcp_result".into()),
            model: None,
            tool_name: Some(tool_def.name.clone()),
            tool: Some(tool_def.name.clone()),
            stage_id: None,
            run_id: None,
            status: status.clone(),
            exit_code: Some(exit_code),
            latency_ms: Some(latency_ms),
            stdout: res.ok.then(|| output.clone()),
            stderr: (!res.ok).then(|| output.clone()),
            message: None,
            ..Default::default()
        });

        McpExecuteResult {
            ok: res.ok,
            status,
            exit_code,
            output,
            truncated,
            latency_ms,
            node_id: self_hex,
            tool: tool_def.name,
            permission_tier: tier,
            approval_id: None,
        }
    }

    /// Execute one namespaced external upstream tool after the same lockdown,
    /// allowlist, schema and single-use approval checks as a local tool.
    #[allow(clippy::too_many_arguments)]
    async fn execute_upstream(
        &self,
        manager: Arc<crate::mcp::upstreams::manager::UpstreamManager>,
        advert: crate::mcp::upstreams::UpstreamToolAdvert,
        req: McpExecuteRequest,
        trusted_signed_peer: bool,
        allowlist: &[String],
        denylist: &[String],
        started: Instant,
    ) -> McpExecuteResult {
        let self_hex = self.swarm.identity().to_hex();
        let tool_name = advert.name.clone();
        let upstream = advert.upstream.clone();
        let tier = PermissionTier::parse(&advert.tier).unwrap_or(PermissionTier::Restricted);

        if crate::mcp::lockdown::blocks(tier) && self.lockdown.is_engaged() {
            let rejection = crate::mcp::lockdown::rejection(&tool_name, tier);
            return McpExecuteResult {
                ok: false,
                status: rejection.status.to_string(),
                exit_code: rejection.exit_code,
                output: rejection.message,
                truncated: false,
                latency_ms: started.elapsed().as_millis() as u64,
                node_id: self_hex,
                tool: tool_name,
                permission_tier: tier,
                approval_id: None,
            };
        }

        if !is_tool_allowed(&tool_name, allowlist, denylist) {
            return McpExecuteResult {
                ok: false,
                status: "denied_by_policy".into(),
                exit_code: 403,
                output: format!(
                    "tool '{}' is blocked by this node's MCP allowlist/denylist",
                    tool_name
                ),
                truncated: false,
                latency_ms: started.elapsed().as_millis() as u64,
                node_id: self_hex,
                tool: tool_name,
                permission_tier: tier,
                approval_id: None,
            };
        }

        if let Err(err) = crate::tools::schema::validate(&advert.input_schema, &req.args) {
            return McpExecuteResult {
                ok: false,
                status: "invalid_args".into(),
                exit_code: 400,
                output: format!("invalid arguments for '{}': {err}", tool_name),
                truncated: false,
                latency_ms: started.elapsed().as_millis() as u64,
                node_id: self_hex,
                tool: tool_name,
                permission_tier: tier,
                approval_id: None,
            };
        }

        if tier.requires_approval() {
            let local_grant_ok = req.approval_id.as_deref().is_some_and(|id| {
                self.approvals
                    .consume_approved_grant(id, &tool_name, &self_hex, &req.args)
            });
            // A signed peer already consumed the grant on the coordinator; its
            // forwarded single-use grant is accepted here exactly once.
            let peer_grant_ok = trusted_signed_peer
                && req.approved
                && req.approval_id.as_deref().is_some_and(|id| {
                    self.approvals
                        .consume_peer_grant_once(id, &tool_name, &req.args)
                });
            if !(local_grant_ok || peer_grant_ok) {
                let approval_id = self.approvals.create_pending_request(
                    tool_name.clone(),
                    self_hex.clone(),
                    tier,
                    req.args.clone(),
                );
                return McpExecuteResult {
                    ok: false,
                    status: "approval_required".into(),
                    exit_code: 403,
                    output: format!(
                        "tool '{}' has permission tier '{}' and requires server-approved approval_id '{}'",
                        tool_name, tier, approval_id
                    ),
                    truncated: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    node_id: self_hex,
                    tool: tool_name,
                    permission_tier: tier,
                    approval_id: Some(approval_id),
                };
            }
        }

        let self_name = self
            .swarm
            .node_info(&self.swarm.identity())
            .map(|n| n.name)
            .unwrap_or_else(|| self_hex[..8.min(self_hex.len())].to_string());
        self.tail_hub.publish(crate::ide::tail::SwarmTailEvent {
            seq: 0,
            timestamp_ms: 0,
            kind: "mcp_dispatch".into(),
            source_node: self_name.clone(),
            target_node: upstream.clone(),
            target_node_id: Some(self_hex.clone()),
            traffic_type: Some("mcp_upstream".into()),
            tool_name: Some(tool_name.clone()),
            tool: Some(tool_name.clone()),
            status: "running".into(),
            message: Some(format!("executing {tool_name} on {upstream}")),
            upstream: Some(upstream.clone()),
            tier: Some(tier.as_str().to_string()),
            ..Default::default()
        });

        // Every upstream call carries a W3C traceparent, even when no inbound
        // one reached this layer.
        let traceparent = crate::trace::TraceContext::new_root().to_traceparent();
        let result = manager
            .call(&tool_name, req.args, Some(&traceparent))
            .await;
        let latency_ms = started.elapsed().as_millis() as u64;
        let (ok, exit_code, status, output) = match result {
            Ok(value) => match crate::mcp::render_tool_result(&value) {
                Ok(text) => (true, 0, "ok".to_string(), text),
                Err(text) => (false, 1, "error".to_string(), text),
            },
            Err(err) => (
                false,
                i32::from(err.exit_code()),
                err.kind.to_string(),
                err.message,
            ),
        };
        let (output, truncated) = truncate_output(&output, DEFAULT_MAX_OUTPUT_BYTES);
        self.tail_hub.publish(crate::ide::tail::SwarmTailEvent {
            seq: 0,
            timestamp_ms: 0,
            kind: "mcp_result".into(),
            source_node: upstream.clone(),
            target_node: self_name,
            target_node_id: Some(self_hex.clone()),
            traffic_type: Some("mcp_result".into()),
            tool_name: Some(tool_name.clone()),
            tool: Some(tool_name.clone()),
            status: status.clone(),
            exit_code: Some(exit_code),
            latency_ms: Some(latency_ms),
            stdout: ok.then(|| output.clone()),
            stderr: (!ok).then(|| output.clone()),
            message: Some(format!("{tool_name} -> {upstream} ({status})")),
            upstream: Some(upstream),
            tier: Some(tier.as_str().to_string()),
            ..Default::default()
        });

        McpExecuteResult {
            ok,
            status,
            exit_code,
            output,
            truncated,
            latency_ms,
            node_id: self_hex,
            tool: tool_name,
            permission_tier: tier,
            approval_id: None,
        }
    }

    /// Upstream name for an advertised tool, for audit stamping.
    pub fn upstream_of_tool(&self, tool: &str) -> Option<String> {
        self.upstreams().and_then(|manager| manager.upstream_of(tool))
    }

    /// Dispatch a tool call across the swarm (`node::tool` or capability-routed).
    pub async fn dispatch(
        &self,
        tool_ref: &str,
        args: Value,
        os_hint: Option<&str>,
        role_hint: Option<&str>,
        approval_id: Option<String>,
        timeout_ms: Option<u64>,
    ) -> McpExecuteResult {
        let started = Instant::now();
        let self_id = self.swarm.identity();
        let (target_id, tool_name, tier) = match self.resolve_target(tool_ref, os_hint, role_hint) {
            Ok(resolved) => resolved,
            Err(msg) => {
                return McpExecuteResult {
                    ok: false,
                    status: "routing_failed".into(),
                    exit_code: 404,
                    output: msg,
                    truncated: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    node_id: self_id.to_hex(),
                    tool: tool_ref.to_string(),
                    permission_tier: PermissionTier::ReadOnly,
                    approval_id: None,
                };
            }
        };

        if crate::mcp::lockdown::blocks(tier) && self.lockdown.is_engaged() {
            let rejection = crate::mcp::lockdown::rejection(&tool_name, tier);
            return McpExecuteResult {
                ok: false,
                status: rejection.status.to_string(),
                exit_code: rejection.exit_code,
                output: rejection.message,
                truncated: false,
                latency_ms: started.elapsed().as_millis() as u64,
                node_id: target_id.to_hex(),
                tool: tool_name,
                permission_tier: tier,
                approval_id: None,
            };
        }

        if target_id == self_id {
            let req = McpExecuteRequest {
                tool: tool_name,
                args,
                timeout_ms,
                approved: false,
                approval_id,
                caller_node_id: Some(self_id.to_hex()),
            };
            return self.execute_local(req, false).await;
        }

        // A worker keeps its own tools but does not fan work out to peers.
        if !self.swarm.is_coordinator() {
            return McpExecuteResult {
                ok: false,
                status: "worker_mode".into(),
                exit_code: 503,
                output: format!(
                    "node is in worker mode; remote MCP routing for '{tool_name}' is paused"
                ),
                truncated: false,
                latency_ms: started.elapsed().as_millis() as u64,
                node_id: target_id.to_hex(),
                tool: tool_name,
                permission_tier: tier,
                approval_id: None,
            };
        }

        if tier.requires_approval() {
            let target_hex = target_id.to_hex();
            let grant_ok = approval_id.as_deref().is_some_and(|id| {
                self.approvals
                    .consume_approved_grant(id, &tool_name, &target_hex, &args)
            });
            if !grant_ok {
                let pending_id = self.approvals.create_pending_request(
                    tool_name.clone(),
                    target_id.to_hex(),
                    tier,
                    args,
                );
                return McpExecuteResult {
                    ok: false,
                    status: "approval_required".into(),
                    exit_code: 403,
                    output: format!(
                        "remote tool '{}' has permission tier '{}' and requires server-approved approval_id '{}'",
                        tool_name, tier, pending_id
                    ),
                    truncated: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    node_id: target_id.to_hex(),
                    tool: tool_name,
                    permission_tier: tier,
                    approval_id: Some(pending_id),
                };
            }
        }

        let req = McpExecuteRequest {
            tool: tool_name.clone(),
            args,
            timeout_ms,
            approved: true,
            approval_id,
            caller_node_id: Some(self_id.to_hex()),
        };

        let Some(target_info) = self.swarm.node_info(&target_id) else {
            return McpExecuteResult {
                ok: false,
                status: "node_not_found".into(),
                exit_code: 404,
                output: format!("target node {target_id} vanished"),
                truncated: false,
                latency_ms: started.elapsed().as_millis() as u64,
                node_id: target_id.to_hex(),
                tool: tool_name,
                permission_tier: tier,
                approval_id: None,
            };
        };

        let addr: SocketAddr = target_info
            .active_endpoint
            .unwrap_or_else(|| SocketAddr::new(target_info.address, target_info.api_port));
        let self_name = self
            .swarm
            .node_info(&self_id)
            .map(|n| n.name)
            .unwrap_or_else(|| self_id.to_hex()[..8].to_string());
        self.tail_hub.publish(crate::ide::tail::SwarmTailEvent {
            seq: 0,
            timestamp_ms: 0,
            kind: "mcp_dispatch".into(),
            source_node: self_name.clone(),
            target_node: target_info.name.clone(),
            source_node_id: Some(self_id.to_hex()),
            target_node_id: Some(target_id.to_hex()),
            traffic_type: Some("mcp_call".into()),
            model: None,
            tool_name: Some(tool_name.clone()),
            tool: Some(tool_name.clone()),
            stage_id: None,
            run_id: None,
            status: "running".into(),
            exit_code: None,
            latency_ms: None,
            stdout: None,
            stderr: None,
            message: Some(format!("remote dispatch {}", tool_name)),
            ..Default::default()
        });
        let body = serde_json::to_value(&req).unwrap_or(Value::Null);
        let call_timeout =
            Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_MCP_TIMEOUT_MS) + 5_000);
        let result = match self
            .node_client
            .post_signed_json(addr, "/api/mcp/execute", &body, call_timeout)
            .await
        {
            Ok((status, val)) => {
                if let Ok(parsed) = serde_json::from_value::<McpExecuteResult>(val.clone()) {
                    parsed
                } else {
                    McpExecuteResult {
                        ok: (200..300).contains(&status),
                        status: format!("http_{status}"),
                        exit_code: if (200..300).contains(&status) {
                            0
                        } else {
                            i32::from(status)
                        },
                        output: val.to_string(),
                        truncated: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        node_id: target_id.to_hex(),
                        tool: tool_name,
                        permission_tier: tier,
                        approval_id: None,
                    }
                }
            }
            Err(e) => McpExecuteResult {
                ok: false,
                status: "remote_error".into(),
                exit_code: 502,
                output: format!("remote MCP execution on {} failed: {e}", target_info.name),
                truncated: false,
                latency_ms: started.elapsed().as_millis() as u64,
                node_id: target_id.to_hex(),
                tool: tool_name,
                permission_tier: tier,
                approval_id: None,
            },
        };
        self.tail_hub.publish(crate::ide::tail::SwarmTailEvent {
            seq: 0,
            timestamp_ms: 0,
            kind: "mcp_result".into(),
            source_node: target_info.name,
            target_node: self_name,
            source_node_id: Some(target_id.to_hex()),
            target_node_id: Some(self_id.to_hex()),
            traffic_type: Some("mcp_result".into()),
            model: None,
            tool_name: Some(result.tool.clone()),
            tool: Some(result.tool.clone()),
            stage_id: None,
            run_id: None,
            status: result.status.clone(),
            exit_code: Some(result.exit_code),
            latency_ms: Some(result.latency_ms),
            stdout: result.ok.then(|| result.output.clone()),
            stderr: (!result.ok).then(|| result.output.clone()),
            message: None,
            ..Default::default()
        });
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::control::{SchedulingEngine, VramBroker};
    use crate::identity::NodeIdentity;
    use crate::registry::ModelRegistry;
    use crate::store::Store;

    #[test]
    fn allowlist_and_denylist_enforcement() {
        assert!(is_tool_allowed("read_file", &[], &[]));
        assert!(!is_tool_allowed(
            "run_command",
            &[],
            &["run_command".into()]
        ));
        assert!(!is_tool_allowed(
            "mcp_git_push",
            &["mcp_git_*".into()],
            &["mcp_git_push".into()]
        ));
        assert!(is_tool_allowed(
            "mcp_git_status",
            &["mcp_git_*".into()],
            &["mcp_git_push".into()]
        ));
        assert!(!is_tool_allowed("write_file", &["read_file".into()], &[]));
    }

    #[test]
    fn output_truncation_is_utf8_safe_and_marked() {
        let input = "hello ".repeat(100);
        let (out, truncated) = truncate_output(&input, 64);
        assert!(truncated);
        assert!(out.contains("[TRUNCATED: output exceeded 64 bytes]"));
        let emoji = "🦀".repeat(30);
        let (out2, truncated2) = truncate_output(&emoji, 10);
        assert!(truncated2);
        assert!(out2.is_char_boundary(out2.len()));
    }

    #[tokio::test]
    async fn lockdown_blocks_mutating_tools_and_leaves_read_only_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("lock.db")).unwrap());
        let ident = NodeIdentity::generate("lock-coord".into()).unwrap();
        let mut cfg = Config::default();
        cfg.tools.workspace = Some(dir.path().join("ws").display().to_string());
        cfg.tools.mcp = vec![crate::config::McpServerConfig {
            name: "ntopng".into(),
            transport: "http".into(),
            url: Some("http://127.0.0.1:9/mcp".into()),
            external: true,
            ..Default::default()
        }];
        let swarm = Arc::new(SwarmControl::new(
            cfg.clone(),
            ident.id(),
            Arc::new(SchedulingEngine::new()),
            Arc::new(VramBroker::new(cfg.vram.clone())),
            store,
            Arc::new(RwLock::new(ModelRegistry::new())),
        ));
        swarm.register_self("lock-coord".into(), "linux".into(), "x86_64".into(), 8080);
        let tools = Arc::new(ToolService::bootstrap(&cfg.tools, dir.path()).await);
        std::fs::write(dir.path().join("ws/keep.txt"), "hello").unwrap();
        let nc = Arc::new(NodeClient::new(
            ident.signing_key().unwrap(),
            ident.id(),
            ident.public_key_hex(),
            Duration::from_secs(5),
        ));
        let router = SwarmToolRouter::new(swarm, tools, nc);

        // An external MCP server can never widen this node's permission surface.
        assert_eq!(
            router
                .configured_tier("ntopng", "mcp_ntopng_write")
                .as_deref(),
            Some("read_only")
        );
        assert!(!router.lockdown().is_engaged());
        assert!(router.set_lockdown(true));

        let blocked = router
            .execute_local(
                McpExecuteRequest {
                    tool: "write_file".into(),
                    args: serde_json::json!({"path": "a.txt", "content": "x"}),
                    timeout_ms: None,
                    approved: true,
                    approval_id: None,
                    caller_node_id: None,
                },
                false,
            )
            .await;
        assert!(!blocked.ok);
        assert_eq!(blocked.status, "lockdown");
        assert_eq!(blocked.exit_code, 423);
        assert!(blocked.output.contains("read-only"), "{}", blocked.output);

        // Read-only tools keep working while the switch is engaged.
        let read = router
            .execute_local(
                McpExecuteRequest {
                    tool: "read_file".into(),
                    args: serde_json::json!({"path": "keep.txt"}),
                    timeout_ms: None,
                    approved: false,
                    approval_id: None,
                    caller_node_id: None,
                },
                false,
            )
            .await;
        assert!(read.ok, "{}", read.output);
        assert!(read.output.contains("hello"));

        // The swarm-wide dispatch path refuses too, before any routing.
        let dispatched = router
            .dispatch(
                "write_file",
                serde_json::json!({"path": "b.txt", "content": "x"}),
                None,
                None,
                None,
                None,
            )
            .await;
        assert_eq!(dispatched.status, "lockdown");
        assert_eq!(dispatched.exit_code, 423);

        assert!(!router.set_lockdown(false));
        assert!(!router.lockdown().is_engaged());
    }

    #[tokio::test]
    async fn cross_node_mcp_routing_and_approval_guard() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("mcp.db")).unwrap());
        let ident = NodeIdentity::generate("coord".into()).unwrap();
        let mut cfg = Config::default();
        cfg.tools.workspace = Some(dir.path().join("ws").display().to_string());
        cfg.tools.mcp.clear();
        let swarm = Arc::new(SwarmControl::new(
            cfg.clone(),
            ident.id(),
            Arc::new(SchedulingEngine::new()),
            Arc::new(VramBroker::new(cfg.vram.clone())),
            store,
            Arc::new(RwLock::new(ModelRegistry::new())),
        ));
        swarm.register_self("coord".into(), "linux".into(), "x86_64".into(), 8080);

        let peer_id = NodeId::from_bytes([42u8; 32]);
        swarm.handle_discovery_event(crate::discovery::DiscoveryEvent::PeerDiscovered(
            crate::discovery::PeerInfo {
                node_id: peer_id,
                name: "win-worker".into(),
                address: "100.64.0.55".parse().unwrap(),
                api_port: 8080,
                models: vec![],
                gpu_vendor: None,
                vram_total_bytes: None,
                vram_used_bytes: None,
                rpc_port: 0,
                inference_port: 1234,
                sig: "sig-win".into(),
                last_seen: Instant::now(),
                source: crate::link::DiscoverySource::Tailscale,
                interface: Some("tailscale0".into()),
                network_type: crate::discovery::NetworkType::Virtual,
            },
        ));
        swarm.set_trust(peer_id, crate::identity::TrustState::Trusted);
        swarm.set_connection_state(peer_id, crate::control::ConnectionState::Connected);
        swarm.update_node_settings(
            peer_id,
            Some(vec!["windows-tools".into()]),
            crate::store::NodeSettings {
                mcp_allowlist: vec!["mcp_win_screenshot".into()],
                mcp_denylist: vec!["mcp_win_wipe".into()],
                ..Default::default()
            },
        );
        // Set peer OS to windows
        {
            // Simulate status update with windows OS
            let status = crate::control::swarm_broker::NodeStatus {
                node_id: peer_id.to_hex(),
                os: "windows".into(),
                hostname: "win-box".into(),
                ..Default::default()
            };
            swarm.apply_remote_status(peer_id, &status);
        }

        let tools = Arc::new(ToolService::bootstrap(&cfg.tools, dir.path()).await);
        let nc = Arc::new(NodeClient::new(
            ident.signing_key().unwrap(),
            ident.id(),
            ident.public_key_hex(),
            Duration::from_secs(5),
        ));
        let router = SwarmToolRouter::new(Arc::clone(&swarm), tools, nc);

        router.update_peer_tools(
            peer_id,
            vec![
                AdvertisedMcpTool {
                    name: "mcp_win_screenshot".into(),
                    server: "win".into(),
                    description: "Capture".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    permission_tier: PermissionTier::ReadOnly,
                    node_id: peer_id.to_hex(),
                    node_name: "win-worker".into(),
                    os: "windows".into(),
                    roles: vec!["windows-tools".into()],
                    upstream: None,
                },
                AdvertisedMcpTool {
                    name: "mcp_win_wipe".into(),
                    server: "win".into(),
                    description: "Blocked".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    permission_tier: PermissionTier::Restricted,
                    node_id: peer_id.to_hex(),
                    node_name: "win-worker".into(),
                    os: "windows".into(),
                    roles: vec!["windows-tools".into()],
                    upstream: None,
                },
            ],
        );

        // Capability routing by OS picks win-worker
        let (target, tool, tier) = router
            .resolve_target("mcp_win_screenshot", Some("windows"), None)
            .unwrap();
        assert_eq!(target, peer_id);
        assert_eq!(tool, "mcp_win_screenshot");
        assert_eq!(tier, PermissionTier::ReadOnly);

        // Explicit node::tool routing works by node name
        let (target2, tool2, _) = router
            .resolve_target("win-worker::mcp_win_screenshot", None, None)
            .unwrap();
        assert_eq!(target2, peer_id);
        assert_eq!(tool2, "mcp_win_screenshot");

        // Denylisted tool is hidden and rejected
        assert!(
            router
                .resolve_target("win-worker::mcp_win_wipe", None, None)
                .is_err()
        );

        // Local mutating tool cannot bypass approval by setting raw approved=true without approval_id.
        let res = router
            .execute_local(
                McpExecuteRequest {
                    tool: "write_file".into(),
                    args: serde_json::json!({"path": "a.txt", "content": "hi"}),
                    timeout_ms: None,
                    approved: true,
                    approval_id: None,
                    caller_node_id: None,
                },
                false,
            )
            .await;
        assert!(!res.ok);
        assert_eq!(res.status, "approval_required");
        let approval_id = res
            .approval_id
            .expect("server must return pending approval_id");

        // Resolving via ApprovalBroker enables single-use execution.
        assert!(router.approvals.resolve(&approval_id, true));
        let res_ok = router
            .execute_local(
                McpExecuteRequest {
                    tool: "write_file".into(),
                    args: serde_json::json!({"path": "a.txt", "content": "hi"}),
                    timeout_ms: None,
                    approved: false,
                    approval_id: Some(approval_id.clone()),
                    caller_node_id: None,
                },
                false,
            )
            .await;
        assert!(res_ok.ok, "{}", res_ok.output);

        // Reusing the same single-use approval_id a second time is rejected.
        let replay = router
            .execute_local(
                McpExecuteRequest {
                    tool: "write_file".into(),
                    args: serde_json::json!({"path": "a.txt", "content": "hi2"}),
                    timeout_ms: None,
                    approved: true,
                    approval_id: Some(approval_id),
                    caller_node_id: None,
                },
                false,
            )
            .await;
        assert!(!replay.ok);
        assert_eq!(replay.status, "approval_required");

        // Argument tampering with a valid approved approval_id is rejected and does not consume the grant.
        let pending_tamper = router
            .execute_local(
                McpExecuteRequest {
                    tool: "write_file".into(),
                    args: serde_json::json!({"path": "safe.txt", "content": "hello"}),
                    timeout_ms: None,
                    approved: false,
                    approval_id: None,
                    caller_node_id: None,
                },
                false,
            )
            .await;
        let tamper_id = pending_tamper.approval_id.unwrap();
        assert!(router.approvals.resolve(&tamper_id, true));
        let tampered = router
            .execute_local(
                McpExecuteRequest {
                    tool: "write_file".into(),
                    args: serde_json::json!({"path": "pwned.txt", "content": "evil"}),
                    timeout_ms: None,
                    approved: false,
                    approval_id: Some(tamper_id),
                    caller_node_id: None,
                },
                false,
            )
            .await;
        assert!(!tampered.ok);
        assert_eq!(tampered.status, "approval_required");

        // Replaying a signed-peer approval_id twice on a worker is rejected.
        let peer_aid = uuid::Uuid::new_v4().to_string();
        let peer_first = router
            .execute_local(
                McpExecuteRequest {
                    tool: "write_file".into(),
                    args: serde_json::json!({"path": "peer.txt", "content": "ok"}),
                    timeout_ms: None,
                    approved: true,
                    approval_id: Some(peer_aid.clone()),
                    caller_node_id: None,
                },
                true,
            )
            .await;
        assert!(peer_first.ok, "{}", peer_first.output);
        let peer_replay = router
            .execute_local(
                McpExecuteRequest {
                    tool: "write_file".into(),
                    args: serde_json::json!({"path": "peer.txt", "content": "ok"}),
                    timeout_ms: None,
                    approved: true,
                    approval_id: Some(peer_aid),
                    caller_node_id: None,
                },
                true,
            )
            .await;
        assert!(!peer_replay.ok);
        assert_eq!(peer_replay.status, "approval_required");

        // Invalid arguments are rejected before execution against input_schema.
        let bad_args = router
            .execute_local(
                McpExecuteRequest {
                    tool: "read_file".into(),
                    args: serde_json::json!({}),
                    timeout_ms: None,
                    approved: false,
                    approval_id: None,
                    caller_node_id: None,
                },
                false,
            )
            .await;
        assert!(!bad_args.ok);
        assert_eq!(bad_args.status, "invalid_args");
        assert_eq!(bad_args.exit_code, 400);

        // Draining local node rejects new MCP executions with 503 status.
        swarm.set_draining(swarm.identity(), true);
        let drained = router
            .execute_local(
                McpExecuteRequest {
                    tool: "read_file".into(),
                    args: serde_json::json!({"path": "a.txt"}),
                    timeout_ms: None,
                    approved: false,
                    approval_id: None,
                    caller_node_id: None,
                },
                false,
            )
            .await;
        assert!(!drained.ok);
        assert_eq!(drained.status, "draining");
        assert_eq!(drained.exit_code, 503);
    }

    // -----------------------------------------------------------------
    // External MCP upstreams
    // -----------------------------------------------------------------

    use crate::config::ExternalServerConfig;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router as AxumRouter};
    use std::sync::atomic::AtomicBool;

    struct MockUpstream {
        addr: std::net::SocketAddr,
        down: Arc<AtomicBool>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockUpstream {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn mock_upstream() -> MockUpstream {
        let down = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&down);
        let app = AxumRouter::new().route(
            "/mcp",
            post(move |Json(body): Json<serde_json::Value>| {
                let flag = Arc::clone(&flag);
                async move {
                    if flag.load(std::sync::atomic::Ordering::SeqCst) {
                        return (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            Json(serde_json::json!({"error": "down"})),
                        )
                            .into_response();
                    }
                    let method = body["method"].as_str().unwrap_or_default();
                    let result = match method {
                        "initialize" => serde_json::json!({
                            "protocolVersion": crate::mcp::MCP_PROTOCOL_VERSION,
                            "capabilities": {},
                            "serverInfo": {"name": "mock", "version": "1"}
                        }),
                        "tools/list" => serde_json::json!({
                            "tools": [{
                                "name": "echo",
                                "description": "Echo",
                                "inputSchema": {"type": "object"}
                            }]
                        }),
                        "tools/call" => serde_json::json!({
                            "content": [{"type": "text", "text": "pong"}]
                        }),
                        _ => serde_json::json!({}),
                    };
                    Json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": result
                    }))
                    .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _: Result<(), _> = axum::serve(listener, app).await;
        });
        MockUpstream {
            addr,
            down,
            handle,
        }
    }

    async fn router_with_upstream(server: &MockUpstream) -> Arc<SwarmToolRouter> {
        router_with_upstream_tier(server, "mutating").await
    }

    async fn router_with_upstream_tier(
        server: &MockUpstream,
        echo_tier: &str,
    ) -> Arc<SwarmToolRouter> {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("upstream.db")).unwrap());
        let ident = NodeIdentity::generate("upstream-coord".into()).unwrap();
        let mut cfg = Config::default();
        cfg.tools.workspace = Some(dir.path().join("ws").display().to_string());
        let swarm = Arc::new(SwarmControl::new(
            cfg.clone(),
            ident.id(),
            Arc::new(SchedulingEngine::new()),
            Arc::new(VramBroker::new(cfg.vram.clone())),
            store,
            Arc::new(RwLock::new(ModelRegistry::new())),
        ));
        swarm.register_self("upstream-coord".into(), "linux".into(), "x86_64".into(), 8080);
        let tools = Arc::new(ToolService::bootstrap(&cfg.tools, dir.path()).await);
        let nc = Arc::new(NodeClient::new(
            ident.signing_key().unwrap(),
            ident.id(),
            ident.public_key_hex(),
            Duration::from_secs(5),
        ));
        let router = Arc::new(SwarmToolRouter::new(swarm, tools, nc));
        let manager = crate::mcp::upstreams::manager::UpstreamManager::new(vec![
            ExternalServerConfig {
                name: "tim".into(),
                enabled: true,
                prefix: "tim".into(),
                transport: "streamable_http".into(),
                url: format!("http://{}/mcp", server.addr),
                default_tier: echo_tier.into(),
                read_only_tools: Vec::new(),
                mutating_tools: Vec::new(),
                restricted_tools: Vec::new(),
                denylist: Vec::new(),
                timeout_secs: 2,
                catalog_ttl_secs: 60,
                auth_token_env: None,
                headers: Default::default(),
            },
        ]);
        manager.start().await;
        router.set_upstreams(manager);
        router
    }

    #[tokio::test]
    async fn upstream_tools_are_advertised_and_run_through_the_router() {
        let server = mock_upstream().await;
        let router = router_with_upstream(&server).await;
        let tools = router.local_tools();
        let echo = tools
            .iter()
            .find(|tool| tool.name == "tim_echo")
            .expect("upstream tool advertised");
        assert_eq!(echo.upstream.as_deref(), Some("tim"));
        assert_eq!(echo.permission_tier, PermissionTier::Mutating);

        // A mutating upstream tool needs a single-use approval first.
        let pending = router
            .execute_local(
                McpExecuteRequest {
                    tool: "tim_echo".into(),
                    args: serde_json::json!({}),
                    timeout_ms: None,
                    approved: false,
                    approval_id: None,
                    caller_node_id: None,
                },
                false,
            )
            .await;
        assert_eq!(pending.status, "approval_required");

        // The same tool can be addressed as `self_node::tim_echo`.
        let node = router.swarm.identity().to_hex();
        let (target, name, tier) = router
            .resolve_target(&format!("{node}::tim_echo"), None, None)
            .expect("node-prefixed upstream tool resolves");
        assert_eq!(target, router.swarm.identity());
        assert_eq!(name, "tim_echo");
        assert_eq!(tier, PermissionTier::Mutating);
        assert_eq!(router.upstream_of_tool("tim_echo").as_deref(), Some("tim"));
    }

    #[tokio::test]
    async fn external_upstream_failure_never_changes_host_node_state() {
        let server = mock_upstream().await;
        // Read-only avoids the approval gate so every call reaches the breaker.
        let router = router_with_upstream_tier(&server, "read_only").await;
        server.down.store(true, std::sync::atomic::Ordering::SeqCst);
        for _ in 0..3 {
            let _ = router
                .execute_local(
                    McpExecuteRequest {
                        tool: "tim_echo".into(),
                        args: serde_json::json!({}),
                        timeout_ms: None,
                        approved: true,
                        approval_id: None,
                        caller_node_id: None,
                    },
                    false,
                )
                .await;
        }
        let started = Instant::now();
        let fast = router
            .execute_local(
                McpExecuteRequest {
                    tool: "tim_echo".into(),
                    args: serde_json::json!({}),
                    timeout_ms: None,
                    approved: true,
                    approval_id: None,
                    caller_node_id: None,
                },
                false,
            )
            .await;
        assert_eq!(fast.status, "unavailable");
        assert!(started.elapsed() < Duration::from_millis(200));
        let node = router
            .swarm
            .node_info(&router.swarm.identity())
            .expect("self node");
        assert_eq!(node.operational_state(), "online");
        assert!(!node.circuit_open);
    }

    #[tokio::test]
    async fn lockdown_blocks_upstream_mutating_tools_before_dispatch() {
        let server = mock_upstream().await;
        let router = router_with_upstream(&server).await;
        assert!(router.set_lockdown(true));
        let blocked = router
            .execute_local(
                McpExecuteRequest {
                    tool: "tim_echo".into(),
                    args: serde_json::json!({}),
                    timeout_ms: None,
                    approved: true,
                    approval_id: None,
                    caller_node_id: None,
                },
                false,
            )
            .await;
        assert_eq!(blocked.status, "lockdown");
        assert_eq!(blocked.exit_code, 423);
    }
}
