//! TOML-based swarm configuration with validation.

use anyhow::{Context, Result};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// Top-level swarm configuration loaded from `lm-swarm.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub node: NodeConfig,
    pub gateway: GatewayConfig,
    pub discovery: DiscoveryConfig,
    pub scheduling: SchedulingConfig,
    pub vram: VramConfig,
    pub auth: AuthConfig,
    pub hardware: HardwareConfig,
    /// Optional llama.cpp backend. Off unless `llama.enabled` is true.
    #[serde(default)]
    pub llama: LlamaConfig,
    /// Local tool loop. Missing from older configs, which keep every default.
    #[serde(default)]
    pub tools: ToolsConfig,
    /// Intelligent orchestration. Missing from older configs, which keep every default.
    #[serde(default)]
    pub orchestrator: OrchestratorConfig,
    /// Integrated IDE (file explorer, editor, terminal) surface. Off the main
    /// inference/data plane; gated by the admin key like the operator API.
    #[serde(default)]
    pub ide: IdeConfig,
    /// Cross-session prefix-hash KV routing and live TTFT/TPOT feedback.
    #[serde(default)]
    pub prefix_cache: PrefixCacheConfig,
    /// W3C trace waterfall persistence.
    #[serde(default)]
    pub traces: TraceConfig,
    /// Thermal and power aware routing penalties.
    #[serde(default)]
    pub thermal: ThermalRoutingConfig,
    /// On-demand `llama.cpp` RPC assimilation.
    #[serde(default)]
    pub assimilate: AssimilateConfig,
    /// Configurable external MCP upstreams (`[[mcp.external_servers]]`).
    #[serde(default)]
    pub mcp: McpRootConfig,
    /// Path this config was loaded from, so a runtime role change can be
    /// written back atomically. Never serialized.
    #[serde(skip)]
    pub config_path: Option<PathBuf>,
}

fn cfg_true() -> bool {
    true
}

/// Cross-session prefix-cache routing (deterministic prompt-head hash -> node).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrefixCacheConfig {
    #[serde(default = "cfg_true")]
    pub enabled: bool,
    #[serde(default = "cfg_prefix_entries")]
    pub max_entries: usize,
    /// Bytes of the canonical request head that are hashed.
    #[serde(default = "cfg_prefix_bytes")]
    pub prefix_bytes: usize,
    /// Score points added to a node that already holds this KV prefix.
    #[serde(default = "cfg_prefix_boost")]
    pub affinity_boost: f64,
    #[serde(default = "cfg_prefix_ttl")]
    pub ttl_secs: u64,
    /// EWMA weight for TTFT/TPOT samples (`0 < alpha <= 1`).
    #[serde(default = "cfg_ewma_alpha")]
    pub ewma_alpha: f64,
}

fn cfg_prefix_entries() -> usize {
    4096
}
fn cfg_prefix_bytes() -> usize {
    2048
}
fn cfg_prefix_boost() -> f64 {
    12.0
}
fn cfg_prefix_ttl() -> u64 {
    1800
}
fn cfg_ewma_alpha() -> f64 {
    0.3
}

impl Default for PrefixCacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_entries: cfg_prefix_entries(),
            prefix_bytes: cfg_prefix_bytes(),
            affinity_boost: cfg_prefix_boost(),
            ttl_secs: cfg_prefix_ttl(),
            ewma_alpha: cfg_ewma_alpha(),
        }
    }
}

/// W3C trace waterfall store bounds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceConfig {
    #[serde(default = "cfg_true")]
    pub enabled: bool,
    /// Oldest traces are pruned once this many exist.
    #[serde(default = "cfg_max_traces")]
    pub max_traces: usize,
    #[serde(default = "cfg_trace_ttl_hours")]
    pub ttl_hours: u64,
}

fn cfg_max_traces() -> usize {
    1000
}
fn cfg_trace_ttl_hours() -> u64 {
    24
}

impl Default for TraceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_traces: cfg_max_traces(),
            ttl_hours: cfg_trace_ttl_hours(),
        }
    }
}

/// Thermal/power router weighting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThermalRoutingConfig {
    #[serde(default = "cfg_true")]
    pub enabled: bool,
    /// Points removed from a GPU that reports an active throttle.
    #[serde(default = "cfg_thermal_penalty")]
    pub throttle_penalty: f64,
    /// Points removed from a card that is pinned at its power limit.
    #[serde(default = "cfg_power_penalty")]
    pub power_cap_penalty: f64,
    /// Temperature where the soft penalty starts to grow.
    #[serde(default = "cfg_hot_c")]
    pub hot_temperature_c: f32,
    #[serde(default = "cfg_hot_slope")]
    pub hot_penalty_per_degree: f64,
}

fn cfg_thermal_penalty() -> f64 {
    40.0
}
fn cfg_power_penalty() -> f64 {
    15.0
}
fn cfg_hot_c() -> f32 {
    85.0
}
fn cfg_hot_slope() -> f64 {
    1.5
}

impl Default for ThermalRoutingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            throttle_penalty: cfg_thermal_penalty(),
            power_cap_penalty: cfg_power_penalty(),
            hot_temperature_c: cfg_hot_c(),
            hot_penalty_per_degree: cfg_hot_slope(),
        }
    }
}

/// On-demand `llama.cpp` RPC assimilation (Borg mode).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssimilateConfig {
    #[serde(default = "cfg_true")]
    pub enabled: bool,
    /// Release the cluster after this long with no in-flight request.
    #[serde(default = "cfg_assimilate_idle")]
    pub idle_timeout_secs: u64,
    /// First `rpc-server` port on a worker; consecutive workers step up by one.
    #[serde(default = "cfg_assimilate_rpc_port")]
    pub rpc_port: u16,
    #[serde(default = "cfg_assimilate_launch_grace")]
    pub launch_grace_secs: u64,
    #[serde(default = "cfg_assimilate_release_grace")]
    pub release_grace_secs: u64,
}

fn cfg_assimilate_idle() -> u64 {
    900
}
fn cfg_assimilate_rpc_port() -> u16 {
    50052
}
fn cfg_assimilate_launch_grace() -> u64 {
    60
}
fn cfg_assimilate_release_grace() -> u64 {
    10
}

impl Default for AssimilateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            idle_timeout_secs: cfg_assimilate_idle(),
            rpc_port: cfg_assimilate_rpc_port(),
            launch_grace_secs: cfg_assimilate_launch_grace(),
            release_grace_secs: cfg_assimilate_release_grace(),
        }
    }
}

/// Sandboxed tools, assisted tool calling, and MCP servers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolsConfig {
    /// When false, `/v1/agent/completions` refuses work. Ordinary chat is unchanged.
    #[serde(default = "default_tools_enabled")]
    pub enabled: bool,
    /// Root directory file tools and commands are jailed to.
    /// Empty uses `<data_dir>/agent-workspace`.
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
    #[serde(default = "default_max_tool_calls")]
    pub max_tool_calls: usize,
    #[serde(default = "default_max_identical")]
    pub max_identical: usize,
    #[serde(default = "default_format_retries")]
    pub max_format_retries: usize,
    #[serde(default = "default_output_tokens")]
    pub max_output_tokens: u64,
    #[serde(default = "default_command_timeout")]
    pub command_timeout_secs: u64,
    #[serde(default = "default_output_bytes")]
    pub max_output_bytes: usize,
    #[serde(default = "default_write_bytes")]
    pub max_write_bytes: usize,
    /// Use bubblewrap for commands when the binary exists.
    #[serde(default = "default_tools_enabled")]
    pub bubblewrap: bool,
    /// Run commands on the host when bubblewrap is not available.
    /// Missing from older configs, which keep the host shell off.
    #[serde(default)]
    pub allow_host_shell: bool,
    /// Permission names to refuse: `fs.read`, `fs.write`, `process.exec`, `mcp`.
    #[serde(default)]
    pub denied_permissions: Vec<String>,
    /// Empty allows every tool category. Names: `file`, `code`, `qr`, `mcp`.
    #[serde(default)]
    pub enabled_capabilities: Vec<String>,
    /// Model id to `native` or `assisted`. These win over a live probe.
    #[serde(default)]
    pub capability_overrides: HashMap<String, String>,
    #[serde(default = "default_ollama_base")]
    pub ollama_base: String,
    /// OpenAI-compatible origin with no `/v1` suffix (llama.cpp or LM Studio direct).
    #[serde(default)]
    pub openai_base: Option<String>,
    #[serde(default)]
    pub mcp: Vec<McpServerConfig>,
    /// Fallback `ttlMs` for a cached MCP `tools/list` catalog that does not
    /// advertise its own cache hints.
    #[serde(default = "default_catalog_ttl_secs")]
    pub catalog_ttl_secs: u64,
    /// Hard ceiling for one daemon-managed async MCP task.
    #[serde(default = "default_async_task_timeout")]
    pub async_task_timeout_secs: u64,
    /// Async tasks kept in memory before the oldest finished one is evicted.
    #[serde(default = "default_max_async_tasks")]
    pub max_async_tasks: usize,
}

fn default_catalog_ttl_secs() -> u64 {
    300
}
fn default_async_task_timeout() -> u64 {
    900
}
fn default_max_async_tasks() -> usize {
    32
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    /// `stdio` or `http`.
    #[serde(default = "default_mcp_transport")]
    pub transport: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Default permission tier for tools on this server: `read_only` | `mutating` | `restricted`.
    #[serde(default)]
    pub permission_tier: Option<String>,
    /// Per-tool permission tier overrides (`tool_name` -> `read_only` | `mutating` | `restricted`).
    #[serde(default)]
    pub tool_tiers: HashMap<String, String>,
    /// Execution timeout in seconds (defaults to 30s).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Max output bytes before safe truncation (defaults to 32768).
    #[serde(default)]
    pub max_output_bytes: Option<usize>,
    /// An HTTP MCP server that is not this daemon: a LAN `ntopng`, for example.
    /// External servers are pinned to the `read_only` tier so a remote server
    /// can never widen this swarm's permission surface.
    #[serde(default)]
    pub external: bool,
    /// Consecutive failures before the server's breaker opens (defaults to 3).
    #[serde(default)]
    pub breaker_failures: Option<u32>,
    /// Seconds an open breaker stays open before a trial call (defaults to 30).
    #[serde(default)]
    pub breaker_cooldown_secs: Option<u64>,
}

fn default_tools_enabled() -> bool {
    true
}
fn default_max_turns() -> usize {
    40
}
fn default_max_tool_calls() -> usize {
    80
}
fn default_max_identical() -> usize {
    3
}
fn default_format_retries() -> usize {
    3
}
fn default_output_tokens() -> u64 {
    4096
}
fn default_command_timeout() -> u64 {
    180
}
fn default_output_bytes() -> usize {
    64 * 1024
}
fn default_write_bytes() -> usize {
    1_000_000
}
fn default_ollama_base() -> String {
    "http://127.0.0.1:11434".into()
}
fn default_mcp_transport() -> String {
    "stdio".into()
}

/// External MCP upstreams. Each entry is an independent network service that
/// this daemon calls; it never starts or stops the upstream process.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpRootConfig {
    #[serde(default)]
    pub external_servers: Vec<ExternalServerConfig>,
}

/// One configurable external MCP server (`[[mcp.external_servers]]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalServerConfig {
    /// Unique display name, e.g. `tim-mcp-bridge`.
    pub name: String,
    #[serde(default = "default_external_enabled")]
    pub enabled: bool,
    /// Namespace slug for advertised tools, e.g. `tim` -> `tim_<tool>`.
    pub prefix: String,
    /// `auto` (Streamable HTTP, then legacy SSE) | `streamable_http` | `sse`.
    #[serde(default = "default_external_transport")]
    pub transport: String,
    /// Upstream MCP endpoint, e.g. `http://127.0.0.1:8765/mcp`.
    pub url: String,
    /// Tier for tools not listed below: `read_only` | `mutating` | `restricted`.
    #[serde(default = "default_external_tier")]
    pub default_tier: String,
    #[serde(default)]
    pub read_only_tools: Vec<String>,
    #[serde(default)]
    pub mutating_tools: Vec<String>,
    #[serde(default)]
    pub restricted_tools: Vec<String>,
    /// Excluded from the catalog and refused on call. Exact name or `*` glob.
    #[serde(default)]
    pub denylist: Vec<String>,
    /// Per-call upstream timeout.
    #[serde(default = "default_external_timeout_secs")]
    pub timeout_secs: u64,
    /// Fallback catalog lifetime; an upstream `ttlMs` wins when advertised.
    #[serde(default = "default_external_catalog_ttl_secs")]
    pub catalog_ttl_secs: u64,
    /// Environment variable that holds the bearer token. No plaintext secret
    /// belongs in the config file.
    #[serde(default)]
    pub auth_token_env: Option<String>,
    /// Extra request headers sent to the upstream.
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

fn default_external_enabled() -> bool {
    true
}
fn default_external_transport() -> String {
    "auto".into()
}
fn default_external_tier() -> String {
    "mutating".into()
}
fn default_external_timeout_secs() -> u64 {
    30
}
fn default_external_catalog_ttl_secs() -> u64 {
    60
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            workspace: None,
            max_turns: default_max_turns(),
            max_tool_calls: default_max_tool_calls(),
            max_identical: default_max_identical(),
            max_format_retries: default_format_retries(),
            max_output_tokens: default_output_tokens(),
            command_timeout_secs: default_command_timeout(),
            max_output_bytes: default_output_bytes(),
            max_write_bytes: default_write_bytes(),
            bubblewrap: true,
            allow_host_shell: false,
            denied_permissions: Vec::new(),
            enabled_capabilities: Vec::new(),
            capability_overrides: HashMap::new(),
            ollama_base: default_ollama_base(),
            openai_base: None,
            mcp: Vec::new(),
            catalog_ttl_secs: default_catalog_ttl_secs(),
            async_task_timeout_secs: default_async_task_timeout(),
            max_async_tasks: default_max_async_tasks(),
        }
    }
}

/// Optional llama.cpp server. This is not LM Studio. Every flag stays off
/// until the binary is present and a real measurement or trusted RPC peer exists.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlamaConfig {
    #[serde(default)]
    pub enabled: bool,
    /// `llama-server` binary. Empty means search `PATH`.
    #[serde(default)]
    pub server_bin: Option<String>,
    /// `rpc-server` binary. Empty means search `PATH`.
    #[serde(default)]
    pub rpc_bin: Option<String>,
    /// Port this node listens on with `rpc-server`. `0` does not listen.
    #[serde(default)]
    pub rpc_port: u16,
    /// OpenAI-compatible port for a locally launched `llama-server`.
    #[serde(default = "default_llama_port")]
    pub listen_port: u16,
    /// Local draft GGUF for speculative decoding. Ignored until a measured
    /// tokens/sec benefit has been recorded from a real completion.
    #[serde(default)]
    pub draft_model: Option<String>,
    /// Directory that may contain `.gguf` files llama-server is allowed to open.
    /// Required when `enabled` is true. Paths outside it stay on LM Studio.
    #[serde(default)]
    pub model_dir: Option<String>,
}

fn default_llama_port() -> u16 {
    18080
}

/// Operating mode for the orchestration engine.
///
/// Ordinary `/v1/chat/completions` requests stay on the existing gateway
/// unless the client asks for orchestration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OrchestratorMode {
    #[default]
    Automatic,
    Direct,
    Swarm,
    Consensus,
    ResourceSaver,
}

impl OrchestratorMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "automatic" | "auto" => Some(Self::Automatic),
            "direct" => Some(Self::Direct),
            "swarm" => Some(Self::Swarm),
            "consensus" => Some(Self::Consensus),
            "resource-saver" | "resource_saver" | "saver" => Some(Self::ResourceSaver),
            _ => None,
        }
    }
}

impl std::fmt::Display for OrchestratorMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Automatic => "automatic",
            Self::Direct => "direct",
            Self::Swarm => "swarm",
            Self::Consensus => "consensus",
            Self::ResourceSaver => "resource-saver",
        })
    }
}

/// Limits for planning, judges, and circuit breakers.
///
/// A missing `[orchestrator]` table keeps these defaults. The engine does not
/// replace the gateway.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchestratorConfig {
    #[serde(default = "default_tools_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub mode: OrchestratorMode,
    #[serde(default = "default_orch_parallel")]
    pub max_parallel: usize,
    #[serde(default = "default_orch_tokens")]
    pub max_tokens_per_agent: u64,
    #[serde(default = "default_orch_turns")]
    pub max_turns_per_agent: u32,
    #[serde(default = "default_orch_depth")]
    pub max_delegation_depth: u32,
    #[serde(default = "default_orch_retries")]
    pub max_retries: u32,
    #[serde(default = "default_orch_timeout")]
    pub agent_timeout_secs: u64,
    #[serde(default = "default_orch_ngram")]
    pub repetition_ngram: usize,
    #[serde(default = "default_orch_threshold")]
    pub repetition_threshold: f32,
    #[serde(default = "default_orch_temp")]
    pub temp_limit_celsius: f32,
    #[serde(default = "default_orch_resume")]
    pub temp_resume_celsius: f32,
    /// `0` disables the power trip. A reading is never invented to fill this.
    #[serde(default)]
    pub power_limit_watts: f32,
    #[serde(default = "default_orch_margin")]
    pub vram_safety_margin_bytes: u64,
    #[serde(default = "default_orch_quorum")]
    pub min_judge_passes: u32,
    #[serde(default = "default_one")]
    pub max_reassessment_rounds: u32,
    /// Rough KV-cache estimate used only for admission. It is not a measurement.
    #[serde(default = "default_kv_bytes")]
    pub kv_bytes_per_token: u64,
    /// When true, a backend that has been explicitly configured may be offered
    /// both GPU indexes. VRAM is still checked per GPU and is never summed.
    #[serde(default)]
    pub multi_gpu_backend: bool,
    #[serde(default = "default_orch_cooldown")]
    pub breaker_cooldown_secs: u64,
    #[serde(default = "default_orch_context")]
    pub context_chars: usize,
}

fn default_orch_parallel() -> usize {
    2
}
fn default_orch_tokens() -> u64 {
    8192
}
fn default_orch_turns() -> u32 {
    8
}
fn default_orch_depth() -> u32 {
    3
}
fn default_orch_retries() -> u32 {
    2
}
fn default_orch_timeout() -> u64 {
    120
}
fn default_orch_ngram() -> usize {
    4
}
fn default_orch_threshold() -> f32 {
    0.6
}
fn default_orch_temp() -> f32 {
    85.0
}
fn default_orch_resume() -> f32 {
    75.0
}
fn default_orch_margin() -> u64 {
    512 * 1024 * 1024
}
fn default_orch_quorum() -> u32 {
    2
}
fn default_one() -> u32 {
    1
}
fn default_kv_bytes() -> u64 {
    2048
}
fn default_orch_cooldown() -> u64 {
    30
}
fn default_orch_context() -> usize {
    12_000
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: OrchestratorMode::Automatic,
            max_parallel: default_orch_parallel(),
            max_tokens_per_agent: default_orch_tokens(),
            max_turns_per_agent: default_orch_turns(),
            max_delegation_depth: default_orch_depth(),
            max_retries: default_orch_retries(),
            agent_timeout_secs: default_orch_timeout(),
            repetition_ngram: default_orch_ngram(),
            repetition_threshold: default_orch_threshold(),
            temp_limit_celsius: default_orch_temp(),
            temp_resume_celsius: default_orch_resume(),
            power_limit_watts: 0.0,
            vram_safety_margin_bytes: default_orch_margin(),
            min_judge_passes: default_orch_quorum(),
            max_reassessment_rounds: default_one(),
            kv_bytes_per_token: default_kv_bytes(),
            multi_gpu_backend: false,
            breaker_cooldown_secs: default_orch_cooldown(),
            context_chars: default_orch_context(),
        }
    }
}

impl Default for LlamaConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            server_bin: None,
            rpc_bin: None,
            rpc_port: 0,
            listen_port: default_llama_port(),
            draft_model: None,
            model_dir: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfig {
    pub name: String,
    /// Runtime role: `coordinator` (full swarm coordination) or `worker`
    /// (local gateway, telemetry, local MCP host and terminals only).
    #[serde(default = "default_node_mode")]
    pub mode: String,
    /// Where the SQLite store lives. Defaults to the user's data directory.
    #[serde(default)]
    pub data_dir: Option<String>,
    /// Port LM Studio listens on for this machine. Advertised in the beacon
    /// and used for local inference. Peers use the port from their beacon.
    #[serde(default = "default_inference_port")]
    pub inference_port: u16,
    /// Configurable local inference backend base URL (e.g. `http://127.0.0.1:1234/v1` or `http://127.0.0.1:11434/v1`).
    #[serde(default)]
    pub inference_base_url: Option<String>,
}

impl NodeConfig {
    /// Returns the local inference origin without trailing `/` or `/v1`.
    pub fn effective_inference_base(&self) -> String {
        if let Some(raw) = self
            .inference_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let trimmed = raw.trim_end_matches('/');
            let base = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
            return base.trim_end_matches('/').to_string();
        }
        let port = if self.inference_port == 0 {
            default_inference_port()
        } else {
            self.inference_port
        };
        format!("http://127.0.0.1:{port}")
    }
}

fn default_inference_port() -> u16 {
    1234
}

fn default_node_mode() -> String {
    "coordinator".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayConfig {
    pub bind_addr: SocketAddr,
    pub request_timeout_secs: u64,
    pub max_request_body_bytes: usize,
    /// Requests per second per client IP on `/v1`. `0` disables the limiter.
    #[serde(default)]
    pub rate_limit_rps: u32,
    /// PEM certificate. Must be set together with `tls_key`, or both empty.
    #[serde(default)]
    pub tls_cert: Option<String>,
    /// PEM private key. Must be set together with `tls_cert`, or both empty.
    #[serde(default)]
    pub tls_key: Option<String>,
    /// Plaintext on a non-loopback address refuses to start unless this is set.
    #[serde(default)]
    pub allow_plaintext_lan: bool,
    /// Proxy remote `/v1/chat/completions` through peer `:8080` so only `:8080` is required over Tailscale.
    /// When false, dispatches directly to the peer's inference port (`:1234`).
    #[serde(default = "default_true")]
    pub proxy_via_gateway: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryConfig {
    pub enabled: bool,
    pub broadcast_port: u16,
    pub broadcast_interval_secs: u64,
    pub peer_timeout_secs: u64,
    /// TCP link probe timeout. The probe runs once per new peer address.
    #[serde(default = "default_probe_timeout_ms")]
    pub probe_timeout_ms: u64,
    /// Browse and advertise `_lm-swarm._tcp` in addition to UDP.
    #[serde(default)]
    pub mdns: bool,
    /// `ip:port` gateway addresses for peers UDP cannot reach. Port is the
    /// peer's gateway port (`gateway.bind_addr`), not the UDP beacon port.
    #[serde(default)]
    pub manual_peers: Vec<String>,
    /// Enable IPv4/IPv6 multicast discovery alongside subnet broadcasts.
    #[serde(default = "default_true")]
    pub multicast: bool,
    /// IPv4 multicast group used when `multicast = true`.
    #[serde(default = "default_multicast_v4_addr")]
    pub multicast_v4_addr: String,
    /// IPv6 link-local multicast group used when `multicast = true` and `ipv6 = true`.
    #[serde(default = "default_multicast_v6_addr")]
    pub multicast_v6_addr: String,
    /// Enable IPv6 discovery and endpoint support.
    #[serde(default = "default_true")]
    pub ipv6: bool,
    /// Optional allow-list of local interface names (empty = all non-virtual LAN interfaces).
    #[serde(default)]
    pub allowed_interfaces: Vec<String>,
    /// Optional allow-list of CIDR subnets (empty = private/link-local/loopback only).
    #[serde(default)]
    pub allowed_subnets: Vec<String>,
    /// Allow non-private/routed IPs when `allowed_subnets` is empty.
    #[serde(default)]
    pub allow_non_private: bool,
    /// Per-source-IP discovery datagram rate limit (0 disables rate limiting).
    #[serde(default = "default_max_packets_per_sec")]
    pub max_packets_per_sec_per_ip: u32,
    /// Interval between active TCP link quality probes on verified endpoints.
    #[serde(default = "default_link_probe_interval_secs")]
    pub link_probe_interval_secs: u64,
    /// Minimum cooldown between non-emergency route switches for a peer.
    #[serde(default = "default_route_switch_cooldown_secs")]
    pub route_switch_cooldown_secs: u64,
    /// Minimum quality score advantage required to switch healthy routes.
    #[serde(default = "default_route_hysteresis_margin")]
    pub route_hysteresis_margin: f32,
    /// Read-only local ARP neighbor awareness for diagnostics.
    #[serde(default)]
    pub enable_arp_awareness: bool,
    /// Enable automatic Tailscale peer discovery via `tailscale status --json`.
    #[serde(default = "default_true")]
    pub tailscale_enabled: bool,
    /// Interval between `tailscale status --json` polls in seconds.
    #[serde(default = "default_tailscale_poll_interval_secs")]
    pub tailscale_poll_interval_secs: u64,
    /// Gateway port probed on discovered Tailscale peers (None = daemon gateway port).
    #[serde(default)]
    pub tailscale_peer_port: Option<u16>,
}

fn default_probe_timeout_ms() -> u64 {
    3_000
}
fn default_true() -> bool {
    true
}
fn default_multicast_v4_addr() -> String {
    "239.255.91.1".to_string()
}
fn default_multicast_v6_addr() -> String {
    "ff02::9101".to_string()
}
fn default_max_packets_per_sec() -> u32 {
    20
}
fn default_link_probe_interval_secs() -> u64 {
    60
}
fn default_route_switch_cooldown_secs() -> u64 {
    15
}
fn default_route_hysteresis_margin() -> f32 {
    0.12
}
fn default_tailscale_poll_interval_secs() -> u64 {
    30
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulingConfig {
    pub profile: SchedulingProfile,
    pub concurrency_limit_per_node: usize,
    pub excluded_nodes: Vec<String>,
    pub manual_priorities: Vec<ManualNodePriority>,
    /// Minimum free VRAM percentage floor (default 15%).
    #[serde(default = "default_vram_floor_percent")]
    pub vram_floor_percent: f32,
    /// Minimum free VRAM floor in MiB (default 1536 MiB).
    #[serde(default = "default_vram_floor_min_mb")]
    pub vram_floor_min_mb: u64,
    /// Wait window in ms for a busy warm node before failing over to a cold node (default 5000ms).
    #[serde(default = "default_warm_wait_window_ms")]
    pub warm_wait_window_ms: u64,
}

fn default_vram_floor_percent() -> f32 {
    15.0
}
fn default_vram_floor_min_mb() -> u64 {
    1536
}
fn default_warm_wait_window_ms() -> u64 {
    5000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SchedulingProfile {
    PerformanceFirst,
    LowestLatency,
    #[default]
    Balanced,
    VramConservation,
    ModelAffinity,
    Manual,
}

impl<'de> Deserialize<'de> for SchedulingProfile {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.to_lowercase().as_str() {
            "performance-first" => Ok(SchedulingProfile::PerformanceFirst),
            "lowest-latency" => Ok(SchedulingProfile::LowestLatency),
            "balanced" => Ok(SchedulingProfile::Balanced),
            "vram-conservation" => Ok(SchedulingProfile::VramConservation),
            "model-affinity" => Ok(SchedulingProfile::ModelAffinity),
            "manual" => Ok(SchedulingProfile::Manual),
            other => Err(serde::de::Error::custom(format!(
                "unknown scheduling profile: {other}"
            ))),
        }
    }
}

impl SchedulingProfile {
    pub fn as_str(&self) -> &'static str {
        match self {
            SchedulingProfile::PerformanceFirst => "performance-first",
            SchedulingProfile::LowestLatency => "lowest-latency",
            SchedulingProfile::Balanced => "balanced",
            SchedulingProfile::VramConservation => "vram-conservation",
            SchedulingProfile::ModelAffinity => "model-affinity",
            SchedulingProfile::Manual => "manual",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().as_str() {
            "performance-first" => Some(SchedulingProfile::PerformanceFirst),
            "lowest-latency" => Some(SchedulingProfile::LowestLatency),
            "balanced" => Some(SchedulingProfile::Balanced),
            "vram-conservation" => Some(SchedulingProfile::VramConservation),
            "model-affinity" => Some(SchedulingProfile::ModelAffinity),
            "manual" => Some(SchedulingProfile::Manual),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            SchedulingProfile::PerformanceFirst => "Performance",
            SchedulingProfile::LowestLatency => "Latency",
            SchedulingProfile::Balanced => "Balanced",
            SchedulingProfile::VramConservation => "VRAM",
            SchedulingProfile::ModelAffinity => "Affinity",
            SchedulingProfile::Manual => "Manual",
        }
    }

    /// What this profile is for, in the words the console shows.
    pub fn summary(&self) -> &'static str {
        match self {
            SchedulingProfile::PerformanceFirst => "Throughput first, then free VRAM and GPU use.",
            SchedulingProfile::LowestLatency => {
                "Measured link latency, and a model that is already loaded."
            }
            SchedulingProfile::Balanced => {
                "Throughput, latency, health, and the hardware samples together."
            }
            SchedulingProfile::VramConservation => {
                "Free VRAM and a model that fits, ahead of speed."
            }
            SchedulingProfile::ModelAffinity => {
                "Keep a model on the node that already has it loaded."
            }
            SchedulingProfile::Manual => "Operator priority outweighs the hardware samples.",
        }
    }

    pub fn all() -> [SchedulingProfile; 6] {
        [
            SchedulingProfile::PerformanceFirst,
            SchedulingProfile::LowestLatency,
            SchedulingProfile::Balanced,
            SchedulingProfile::VramConservation,
            SchedulingProfile::ModelAffinity,
            SchedulingProfile::Manual,
        ]
    }
}

impl Serialize for SchedulingProfile {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualNodePriority {
    pub node_id: String,
    pub priority: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VramConfig {
    pub safety_margin_bytes: u64,
    pub load_timeout_secs: u64,
    pub unload_timeout_secs: u64,
    /// System RAM left for the OS and desktop. `0` uses 2 GiB.
    #[serde(default)]
    pub ram_reserve_bytes: u64,
    /// Per-node model-swap cooldown in seconds (default 120s).
    #[serde(default = "default_model_swap_cooldown_secs")]
    pub model_swap_cooldown_secs: u64,
}

fn default_model_swap_cooldown_secs() -> u64 {
    120
}

impl Default for VramConfig {
    fn default() -> Self {
        Self {
            safety_margin_bytes: 0,
            load_timeout_secs: 0,
            unload_timeout_secs: 0,
            ram_reserve_bytes: 0,
            model_swap_cooldown_secs: default_model_swap_cooldown_secs(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthConfig {
    pub enabled: bool,
    #[serde(default)]
    pub gateway_api_key: Option<String>,
    #[serde(default)]
    pub admin_api_key: Option<String>,
    pub trusted_nodes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareConfig {
    pub telemetry_interval_ms: u64,
}

/// Integrated IDE surface: file explorer, editor, and integrated terminal.
///
/// The workspace is a directory on this machine that the file explorer and
/// terminal may read and write. It is jail-checked like the agent tool
/// workspace, so the IDE cannot reach outside it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IdeConfig {
    /// Workspace root for the file explorer and terminal. Empty defaults to
    /// `<data_dir>/ide-workspace`.
    #[serde(default)]
    pub workspace_dir: Option<String>,
    /// Allow non-loopback clients to access `/api/fs/*` and `/api/terminal`.
    /// Off by default so binding `0.0.0.0` exposes only inference and peer APIs.
    #[serde(default)]
    pub allow_remote: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            node: NodeConfig {
                name: hostname::get()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "lm-swarm-node".to_string()),
                mode: default_node_mode(),
                data_dir: None,
                inference_port: default_inference_port(),
                inference_base_url: None,
            },
            gateway: GatewayConfig {
                bind_addr: "0.0.0.0:8080".parse().unwrap(),
                request_timeout_secs: 300,
                max_request_body_bytes: 16 * 1024 * 1024,
                rate_limit_rps: 0,
                tls_cert: None,
                tls_key: None,
                allow_plaintext_lan: true,
                proxy_via_gateway: true,
            },
            discovery: DiscoveryConfig {
                enabled: true,
                broadcast_port: 9101,
                broadcast_interval_secs: 5,
                peer_timeout_secs: 30,
                probe_timeout_ms: default_probe_timeout_ms(),
                mdns: false,
                manual_peers: Vec::new(),
                multicast: true,
                multicast_v4_addr: default_multicast_v4_addr(),
                multicast_v6_addr: default_multicast_v6_addr(),
                ipv6: true,
                allowed_interfaces: Vec::new(),
                allowed_subnets: Vec::new(),
                allow_non_private: false,
                max_packets_per_sec_per_ip: default_max_packets_per_sec(),
                link_probe_interval_secs: default_link_probe_interval_secs(),
                route_switch_cooldown_secs: default_route_switch_cooldown_secs(),
                route_hysteresis_margin: default_route_hysteresis_margin(),
                enable_arp_awareness: false,
                tailscale_enabled: true,
                tailscale_poll_interval_secs: default_tailscale_poll_interval_secs(),
                tailscale_peer_port: None,
            },
            scheduling: SchedulingConfig {
                profile: SchedulingProfile::Balanced,
                concurrency_limit_per_node: 1,
                excluded_nodes: Vec::new(),
                manual_priorities: Vec::new(),
                vram_floor_percent: default_vram_floor_percent(),
                vram_floor_min_mb: default_vram_floor_min_mb(),
                warm_wait_window_ms: default_warm_wait_window_ms(),
            },
            vram: VramConfig {
                safety_margin_bytes: 2 * 1024 * 1024 * 1024, // 2 GiB
                load_timeout_secs: 300,
                unload_timeout_secs: 120,
                ram_reserve_bytes: 0,
                model_swap_cooldown_secs: default_model_swap_cooldown_secs(),
            },
            auth: AuthConfig {
                enabled: true,
                gateway_api_key: None,
                admin_api_key: None,
                trusted_nodes: Vec::new(),
            },
            hardware: HardwareConfig {
                telemetry_interval_ms: 1000,
            },
            llama: LlamaConfig::default(),
            tools: ToolsConfig::default(),
            orchestrator: OrchestratorConfig::default(),
            ide: IdeConfig::default(),
            prefix_cache: PrefixCacheConfig::default(),
            traces: TraceConfig::default(),
            thermal: ThermalRoutingConfig::default(),
            assimilate: AssimilateConfig::default(),
            mcp: McpRootConfig::default(),
            config_path: None,
        }
    }
}

/// Rewrite only `node.mode` in an existing TOML file.
///
/// The file is parsed into a value tree, one key changes, then a sibling temp
/// file is flushed and renamed over the original. Every other setting, table
/// and value survives the round-trip.
pub fn persist_node_mode(path: &Path, mode: crate::control::role::NodeMode) -> Result<()> {
    static NEXT_TEMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let text = fs::read_to_string(path)
        .with_context(|| format!("reading config {} for a mode change", path.display()))?;
    let mut value: toml::Value =
        toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))?;
    let root = value
        .as_table_mut()
        .context("config root must be a TOML table")?;
    let node = root
        .entry("node")
        .or_insert_with(|| toml::Value::Table(Default::default()));
    node.as_table_mut()
        .context("node must be a TOML table")?
        .insert(
            "mode".to_string(),
            toml::Value::String(mode.as_str().to_string()),
        );
    let body = toml::to_string_pretty(&value).context("serializing config update")?;
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let file_name = path
        .file_name()
        .unwrap_or(std::ffi::OsStr::new("lm-swarm.toml"));
    let tmp = directory.join(format!(
        ".{}.{}.{}.tmp",
        file_name.to_string_lossy(),
        std::process::id(),
        NEXT_TEMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let wrote = (|| -> Result<()> {
        let mut file = create_private_file(&tmp)?;
        std::io::Write::write_all(&mut file, body.as_bytes())
            .context("writing config update")?;
        file.sync_all().context("flushing config update")?;
        drop(file);
        // `std::fs::rename` replaces the target on Unix and on Windows
        // (MoveFileEx with MOVEFILE_REPLACE_EXISTING).
        fs::rename(&tmp, path).context("replacing config file with the new mode")?;
        Ok(())
    })();
    if wrote.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    wrote
}

impl Config {
    /// Load configuration from a TOML file, merging missing keys with defaults.
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        Self::load_str(&text).with_context(|| format!("parsing config {}", path.display()))
    }

    pub fn load_str(text: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(text).context("parsing config")?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Write a new config. Auth is on, both keys are random, and the gateway
    /// binds to loopback. The file is mode 0600 so the keys are not world-readable.
    pub fn write_default(path: &Path) -> Result<()> {
        let mut cfg = Config::default();
        cfg.auth.gateway_api_key = Some(random_api_key());
        cfg.auth.admin_api_key = Some(random_api_key());
        let text = toml::to_string_pretty(&cfg).context("serializing default config")?;
        let directory = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                fs::create_dir_all(parent).context("creating config directory")?;
                parent.to_path_buf()
            }
            _ => PathBuf::from("."),
        };
        let file_name = path
            .file_name()
            .unwrap_or(std::ffi::OsStr::new("lm-swarm.toml"));
        let mut tmp_name = std::ffi::OsString::from(".");
        tmp_name.push(file_name);
        tmp_name.push(format!(".{}.tmp", std::process::id()));
        let tmp = directory.join(tmp_name);
        let wrote = (|| -> Result<()> {
            let mut file = create_private_file(&tmp)?;
            std::io::Write::write_all(&mut file, text.as_bytes()).context("writing config file")?;
            file.sync_all().context("flushing config file")?;
            drop(file);
            fs::rename(&tmp, path).context("replacing config file")?;
            Ok(())
        })();
        if wrote.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        wrote
    }

    pub fn validate(&self) -> Result<()> {
        if self.node.name.is_empty() {
            anyhow::bail!("node.name must not be empty");
        }
        if crate::control::role::NodeMode::parse(&self.node.mode).is_none() {
            anyhow::bail!(
                "node.mode must be 'coordinator' or 'worker', got '{}'",
                self.node.mode
            );
        }
        if self.vram.safety_margin_bytes == 0 {
            anyhow::bail!("vram.safety_margin_bytes must be > 0");
        }
        if self.discovery.peer_timeout_secs == 0 {
            anyhow::bail!("discovery.peer_timeout_secs must be > 0");
        }
        if self.discovery.enabled && self.discovery.broadcast_interval_secs == 0 {
            anyhow::bail!("discovery.broadcast_interval_secs must be > 0");
        }
        if self.hardware.telemetry_interval_ms == 0 {
            anyhow::bail!("hardware.telemetry_interval_ms must be > 0");
        }
        if self.gateway.request_timeout_secs == 0 {
            anyhow::bail!("gateway.request_timeout_secs must be > 0");
        }
        if self.discovery.probe_timeout_ms == 0 {
            anyhow::bail!("discovery.probe_timeout_ms must be > 0");
        }
        for peer in &self.discovery.manual_peers {
            parse_manual_peer(peer)
                .with_context(|| format!("discovery.manual_peers entry '{peer}'"))?;
        }
        if self.discovery.multicast {
            let v4: std::net::Ipv4Addr = self
                .discovery
                .multicast_v4_addr
                .trim()
                .parse()
                .with_context(|| {
                    format!(
                        "invalid discovery.multicast_v4_addr '{}'",
                        self.discovery.multicast_v4_addr
                    )
                })?;
            if !v4.is_multicast() {
                anyhow::bail!(
                    "discovery.multicast_v4_addr '{}' is not a multicast IPv4 address",
                    v4
                );
            }
            if self.discovery.ipv6 {
                let v6: std::net::Ipv6Addr = self
                    .discovery
                    .multicast_v6_addr
                    .trim()
                    .parse()
                    .with_context(|| {
                        format!(
                            "invalid discovery.multicast_v6_addr '{}'",
                            self.discovery.multicast_v6_addr
                        )
                    })?;
                if !v6.is_multicast() {
                    anyhow::bail!(
                        "discovery.multicast_v6_addr '{}' is not a multicast IPv6 address",
                        v6
                    );
                }
            }
        }
        for cidr in &self.discovery.allowed_subnets {
            let trimmed = cidr.trim();
            if !trimmed.is_empty() {
                crate::discovery::interfaces::parse_cidr(trimmed)
                    .with_context(|| format!("discovery.allowed_subnets entry '{trimmed}'"))?;
            }
        }
        if !(0.0..=0.5).contains(&self.discovery.route_hysteresis_margin) {
            anyhow::bail!("discovery.route_hysteresis_margin must be between 0.0 and 0.5");
        }
        if self.discovery.link_probe_interval_secs == 0 {
            anyhow::bail!("discovery.link_probe_interval_secs must be > 0");
        }
        if self.discovery.tailscale_enabled && self.discovery.tailscale_poll_interval_secs == 0 {
            anyhow::bail!("discovery.tailscale_poll_interval_secs must be > 0");
        }
        if self.discovery.tailscale_peer_port == Some(0) {
            anyhow::bail!("discovery.tailscale_peer_port must be > 0");
        }
        validate_tls(
            self.gateway.tls_cert.as_deref(),
            self.gateway.tls_key.as_deref(),
        )?;
        let tls_on = self
            .gateway
            .tls_cert
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && self
                .gateway
                .tls_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        if !tls_on
            && !self.gateway.bind_addr.ip().is_loopback()
            && !self.gateway.allow_plaintext_lan
        {
            anyhow::bail!(
                "gateway.bind_addr {} is not loopback and TLS is off; set gateway.allow_plaintext_lan = true to serve plaintext on the LAN",
                self.gateway.bind_addr
            );
        }
        // Auth with no key configured would lock out every client; refuse to start instead.
        if self.auth.enabled
            && (self
                .auth
                .gateway_api_key
                .as_deref()
                .is_none_or(str::is_empty)
                || self.auth.admin_api_key.as_deref().is_none_or(str::is_empty))
        {
            anyhow::bail!(
                "auth.enabled requires non-empty auth.gateway_api_key and auth.admin_api_key"
            );
        }
        if self.tools.max_turns == 0
            || self.tools.max_tool_calls == 0
            || self.tools.command_timeout_secs == 0
        {
            anyhow::bail!(
                "tools.max_turns, tools.max_tool_calls, and tools.command_timeout_secs must be > 0"
            );
        }
        crate::mcp::upstreams::policy::validate_external(
            &self.mcp.external_servers,
            crate::mcp::upstreams::policy::BUILTIN_TOOL_NAMES,
        )
        .context("mcp.external_servers")?;
        let orch = &self.orchestrator;
        if orch.max_parallel == 0
            || orch.max_tokens_per_agent == 0
            || orch.max_turns_per_agent == 0
            || orch.agent_timeout_secs == 0
            || orch.repetition_ngram == 0
            || orch.vram_safety_margin_bytes == 0
            || orch.min_judge_passes == 0
            || orch.context_chars < 256
            || orch.temp_resume_celsius > orch.temp_limit_celsius
        {
            anyhow::bail!("orchestrator limits are inconsistent or zero");
        }
        if self.llama.enabled {
            match self
                .llama
                .model_dir
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(dir) if Path::new(dir).is_dir() => {}
                _ => anyhow::bail!(
                    "llama.enabled requires llama.model_dir to be an existing directory"
                ),
            }
        }
        Ok(())
    }

    pub fn effective_tailscale_peer_port(&self) -> u16 {
        self.discovery
            .tailscale_peer_port
            .filter(|&p| p != 0)
            .unwrap_or_else(|| self.gateway.bind_addr.port())
    }

    pub fn apply_env_overrides(&mut self) {
        self.apply_env_overrides_with(|k| std::env::var(k).ok());
    }

    pub(crate) fn apply_env_overrides_with<F>(&mut self, get: F)
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(val) = get("LM_SWARM_TAILSCALE_ENABLED") {
            match val.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => self.discovery.tailscale_enabled = true,
                "0" | "false" | "no" | "off" => self.discovery.tailscale_enabled = false,
                _ => {}
            }
        }
        if let Some(val) = get("LM_SWARM_TAILSCALE_POLL_INTERVAL_SECS")
            && let Ok(secs) = val.trim().parse::<u64>()
            && secs > 0
        {
            self.discovery.tailscale_poll_interval_secs = secs;
        }
        if let Some(val) = get("LM_SWARM_TAILSCALE_PEER_PORT")
            && let Ok(port) = val.trim().parse::<u16>()
            && port > 0
        {
            self.discovery.tailscale_peer_port = Some(port);
        }
        if let Some(val) = get("LM_SWARM_BIND_ADDR")
            && let Ok(addr) = val.trim().parse::<SocketAddr>()
        {
            self.gateway.bind_addr = addr;
        }
        if let Some(val) = get("LM_SWARM_ALLOW_PLAINTEXT_LAN") {
            match val.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => self.gateway.allow_plaintext_lan = true,
                "0" | "false" | "no" | "off" => self.gateway.allow_plaintext_lan = false,
                _ => {}
            }
        }
        if let Some(val) = get("LM_SWARM_INFERENCE_URL") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                self.node.inference_base_url = Some(trimmed.to_string());
            }
        }
        if let Some(val) = get("LM_SWARM_INFERENCE_PORT")
            && let Ok(port) = val.trim().parse::<u16>()
            && port > 0
        {
            self.node.inference_port = port;
        }
        if let Some(val) = get("LM_SWARM_PROXY_VIA_GATEWAY") {
            match val.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => self.gateway.proxy_via_gateway = true,
                "0" | "false" | "no" | "off" => self.gateway.proxy_via_gateway = false,
                _ => {}
            }
        }
        if let Some(val) = get("LM_SWARM_IDE_ALLOW_REMOTE") {
            match val.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => self.ide.allow_remote = true,
                "0" | "false" | "no" | "off" => self.ide.allow_remote = false,
                _ => {}
            }
        }
    }
}

fn random_api_key() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Creates an empty file that is owner-readable before any key material is written.
fn create_private_file(path: &Path) -> Result<fs::File> {
    use std::fs::OpenOptions;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("creating private config {}", path.display()))
    }
    #[cfg(not(unix))]
    {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("creating private config {}", path.display()))?;
        restrict_config_file(path)?;
        Ok(file)
    }
}

#[cfg_attr(unix, allow(dead_code))]
fn restrict_config_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path)
            .context("reading config file mode")?
            .permissions();
        perms.set_mode(0o600);
        fs::set_permissions(path, perms).context("restricting config file to owner read/write")?;
    }
    #[cfg(windows)]
    {
        // ProgramData is readable by every local user. The file holds both API keys.
        let user =
            std::env::var("USERNAME").context("reading USERNAME to restrict the config file")?;
        let file = path.display().to_string();
        let status = std::process::Command::new("icacls")
            .args([
                file.as_str(),
                "/inheritance:r",
                "/grant:r",
                &format!("{user}:(R,W)"),
                "/grant:r",
                "SYSTEM:(R)",
                "/grant:r",
                "*S-1-5-32-544:(R)",
            ])
            .status()
            .context("running icacls")?;
        if !status.success() {
            anyhow::bail!("icacls could not restrict {}", path.display());
        }
    }
    Ok(())
}

/// Parsed peer gateway target: either a literal socket address or a hostname + port (e.g. MagicDNS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerAddress {
    Socket(SocketAddr),
    HostPort { host: String, port: u16 },
}

impl std::fmt::Display for PeerAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PeerAddress::Socket(addr) => write!(f, "{addr}"),
            PeerAddress::HostPort { host, port } => write!(f, "{host}:{port}"),
        }
    }
}

impl PeerAddress {
    /// Resolve into concrete socket addresses (IPv4 sorted before IPv6, deduplicated).
    pub async fn resolve(&self) -> Result<Vec<SocketAddr>> {
        match self {
            PeerAddress::Socket(sa) => Ok(vec![*sa]),
            PeerAddress::HostPort { host, port } => {
                let resolved = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    tokio::net::lookup_host((host.as_str(), *port)),
                )
                .await
                .with_context(|| format!("DNS lookup timed out for '{host}:{port}'"))?
                .with_context(|| format!("could not resolve hostname '{host}'"))?;

                let mut addrs: Vec<SocketAddr> = resolved
                    .filter(|sa| !sa.ip().is_unspecified() && !sa.ip().is_multicast())
                    .collect();
                addrs.sort_by_key(|sa| (sa.is_ipv6(), sa.ip().to_string(), sa.port()));
                addrs.dedup();
                if addrs.is_empty() {
                    anyhow::bail!("hostname '{host}' resolved to no usable addresses");
                }
                Ok(addrs)
            }
        }
    }
}

/// Trim whitespace, strip accidental `http://` / `https://` prefixes, and drop trailing slashes.
pub fn normalize_peer_input(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_scheme = if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://") {
        &trimmed[8..]
    } else if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
        &trimmed[7..]
    } else {
        trimmed
    };
    without_scheme.trim_end_matches('/').trim().to_string()
}

fn is_valid_rfc1123_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || host.contains(':') {
        return false;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels
        .iter()
        .all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_digit()))
    {
        return false;
    }
    labels.iter().all(|label| {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        let bytes = label.as_bytes();
        bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
            && bytes
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// `ip:port` or `host:port` (such as MagicDNS) where the port is the peer's gateway port.
pub fn parse_manual_peer(value: &str) -> Result<PeerAddress> {
    let cleaned = normalize_peer_input(value);
    if cleaned.is_empty()
        || cleaned.contains('/')
        || cleaned.contains('?')
        || cleaned.contains('#')
        || cleaned.contains('@')
        || cleaned.chars().any(char::is_whitespace)
    {
        anyhow::bail!("expected host:port or ip:port, got '{value}'");
    }

    if let Ok(addr) = cleaned.parse::<SocketAddr>() {
        if addr.ip().is_unspecified() {
            anyhow::bail!("manual peer address must be a specific ip, not {addr}");
        }
        if addr.port() == 0 {
            anyhow::bail!("manual peer port must not be 0");
        }
        return Ok(PeerAddress::Socket(addr));
    }

    if cleaned.starts_with('[') {
        anyhow::bail!("expected [ipv6]:port, got '{value}'");
    }

    let Some((raw_host, port_str)) = cleaned.rsplit_once(':') else {
        anyhow::bail!("expected host:port or ip:port, got '{value}'");
    };
    let port: u16 = port_str
        .parse()
        .with_context(|| format!("invalid port in '{value}'"))?;
    if port == 0 {
        anyhow::bail!("manual peer port must not be 0");
    }

    let host = raw_host.trim_end_matches('.');
    if !is_valid_rfc1123_hostname(host) {
        anyhow::bail!("invalid hostname or ip in '{value}'");
    }
    Ok(PeerAddress::HostPort {
        host: host.to_ascii_lowercase(),
        port,
    })
}

pub use parse_manual_peer as parse_peer_address;

/// Both TLS paths empty means plaintext. One path, or a missing file, refuses to start.
pub fn validate_tls(cert: Option<&str>, key: Option<&str>) -> Result<()> {
    let cert = cert.map(str::trim).filter(|s| !s.is_empty());
    let key = key.map(str::trim).filter(|s| !s.is_empty());
    match (cert, key) {
        (None, None) => Ok(()),
        (Some(_), None) | (None, Some(_)) => {
            anyhow::bail!(
                "gateway.tls_cert and gateway.tls_key must both be set, or both be empty"
            );
        }
        (Some(cert), Some(key)) => {
            if !Path::new(cert).is_file() {
                anyhow::bail!("gateway.tls_cert is not a readable file: {cert}");
            }
            if !Path::new(key).is_file() {
                anyhow::bail!("gateway.tls_key is not a readable file: {key}");
            }
            Ok(())
        }
    }
}

pub fn default_config_path() -> Result<PathBuf> {
    dirs_next::config_dir()
        .ok_or_else(|| anyhow::anyhow!("cannot locate config directory"))
        .map(|d| d.join("lm-swarm").join("lm-swarm.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_default_config() {
        let cfg = Config::default();
        let toml = toml::to_string(&cfg).unwrap();
        let parsed: Config = toml::from_str(&toml).unwrap();
        assert_eq!(cfg.node.name, parsed.node.name);
        assert_eq!(
            cfg.gateway.bind_addr.to_string(),
            parsed.gateway.bind_addr.to_string()
        );
    }

    #[test]
    fn write_and_load_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lm-swarm.toml");
        Config::write_default(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert!(!loaded.node.name.is_empty());
        assert_eq!(loaded.gateway.bind_addr.to_string(), "0.0.0.0:8080");
        assert!(loaded.gateway.allow_plaintext_lan);
        assert!(loaded.gateway.proxy_via_gateway);
        assert!(loaded.auth.enabled);
        let gateway_key = loaded.auth.gateway_api_key.as_deref().unwrap_or("");
        let admin_key = loaded.auth.admin_api_key.as_deref().unwrap_or("");
        assert_eq!(gateway_key.len(), 64);
        assert_eq!(admin_key.len(), 64);
        assert_ne!(gateway_key, admin_key);
        assert_eq!(loaded.gateway.rate_limit_rps, 0);
        assert!(loaded.gateway.tls_cert.is_none());
        assert!(!loaded.discovery.mdns);
        assert!(!loaded.llama.enabled);
        assert_eq!(loaded.node.inference_port, 1234);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "lm-swarm.toml")
            .collect();
        assert!(leftovers.is_empty(), "left {leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_config_file_is_private_before_the_keys_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.toml");
        let file = create_private_file(&path).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(file.metadata().unwrap().len(), 0);
    }

    #[test]
    fn older_config_without_new_keys_still_loads() {
        let toml = r#"
[node]
name = "n"
[gateway]
bind_addr = "127.0.0.1:8080"
request_timeout_secs = 30
max_request_body_bytes = 1024
[discovery]
enabled = true
broadcast_port = 9101
broadcast_interval_secs = 5
peer_timeout_secs = 30
[scheduling]
profile = "balanced"
concurrency_limit_per_node = 1
excluded_nodes = []
manual_priorities = []
[vram]
safety_margin_bytes = 1
load_timeout_secs = 10
unload_timeout_secs = 10
[auth]
enabled = false
trusted_nodes = []
[hardware]
telemetry_interval_ms = 1000
"#;
        let cfg = Config::load_str(toml).unwrap();
        assert_eq!(cfg.gateway.rate_limit_rps, 0);
        assert!(cfg.discovery.manual_peers.is_empty());
        assert!(!cfg.llama.enabled);
        assert!(cfg.tools.enabled);
        assert_eq!(cfg.tools.max_turns, 40);
        assert!(cfg.orchestrator.enabled);
        assert_eq!(cfg.orchestrator.mode, OrchestratorMode::Automatic);
        assert!(!cfg.orchestrator.multi_gpu_backend);
        assert_eq!(cfg.tools.ollama_base, "http://127.0.0.1:11434");
        assert!(cfg.discovery.multicast);
        assert_eq!(cfg.discovery.multicast_v4_addr, "239.255.91.1");
        assert_eq!(cfg.discovery.multicast_v6_addr, "ff02::9101");
        assert!(cfg.discovery.ipv6);
        assert_eq!(cfg.discovery.link_probe_interval_secs, 60);
        assert_eq!(cfg.discovery.route_switch_cooldown_secs, 15);
        assert!(cfg.discovery.tailscale_enabled);
        assert_eq!(cfg.discovery.tailscale_poll_interval_secs, 30);
        assert_eq!(cfg.discovery.tailscale_peer_port, None);
        assert_eq!(cfg.effective_tailscale_peer_port(), 8080);
        assert!(!cfg.ide.allow_remote);
    }

    #[test]
    fn tailscale_env_overrides_apply_cleanly() {
        let mut cfg = Config::default();
        cfg.auth.enabled = false;
        assert_eq!(cfg.effective_tailscale_peer_port(), 8080);
        assert!(!cfg.ide.allow_remote);
        cfg.apply_env_overrides_with(|k| match k {
            "LM_SWARM_TAILSCALE_ENABLED" => Some("false".into()),
            "LM_SWARM_TAILSCALE_POLL_INTERVAL_SECS" => Some("45".into()),
            "LM_SWARM_TAILSCALE_PEER_PORT" => Some("9090".into()),
            "LM_SWARM_IDE_ALLOW_REMOTE" => Some("true".into()),
            _ => None,
        });
        assert!(!cfg.discovery.tailscale_enabled);
        assert_eq!(cfg.discovery.tailscale_poll_interval_secs, 45);
        assert_eq!(cfg.discovery.tailscale_peer_port, Some(9090));
        assert_eq!(cfg.effective_tailscale_peer_port(), 9090);
        assert!(cfg.ide.allow_remote);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn discovery_validation_checks_multicast_and_subnets() {
        let mut cfg = Config::default();
        cfg.auth.enabled = false;
        cfg.discovery.multicast_v4_addr = "192.168.1.1".into();
        assert!(cfg.validate().is_err());
        cfg.discovery.multicast_v4_addr = "239.255.91.1".into();
        cfg.discovery.allowed_subnets = vec!["bad-cidr".into()];
        assert!(cfg.validate().is_err());
        cfg.discovery.allowed_subnets = vec!["10.0.0.0/8".into(), "fd00::/8".into()];
        assert!(cfg.validate().is_ok());
        cfg.discovery.route_hysteresis_margin = 0.9;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn tls_fails_closed_when_misconfigured() {
        let mut cfg = Config::default();
        assert!(validate_tls(None, None).is_ok());
        cfg.gateway.tls_cert = Some("missing-cert.pem".into());
        assert!(cfg.validate().is_err());
        cfg.gateway.tls_key = Some("missing-key.pem".into());
        assert!(cfg.validate().is_err());
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("cert.pem");
        let key = dir.path().join("key.pem");
        std::fs::write(&cert, b"cert").unwrap();
        std::fs::write(&key, b"key").unwrap();
        cfg.gateway.tls_cert = Some(cert.display().to_string());
        cfg.gateway.tls_key = Some(key.display().to_string());
        cfg.auth.gateway_api_key = Some("gateway-key".into());
        cfg.auth.admin_api_key = Some("admin-key".into());
        assert!(cfg.validate().is_ok());
        cfg.auth.admin_api_key = None;
        assert!(cfg.validate().is_err());
        let model_dir = dir.path().join("models");
        std::fs::create_dir(&model_dir).unwrap();
        cfg.auth.admin_api_key = Some("admin-key".into());
        cfg.llama.enabled = true;
        assert!(cfg.validate().is_err());
        cfg.llama.model_dir = Some(model_dir.display().to_string());
        assert!(cfg.validate().is_ok());
        cfg.llama.enabled = false;
        cfg.gateway.tls_cert = None;
        cfg.gateway.tls_key = None;
        cfg.gateway.bind_addr = "0.0.0.0:8080".parse().unwrap();
        cfg.gateway.allow_plaintext_lan = false;
        assert!(cfg.validate().is_err());
        cfg.gateway.allow_plaintext_lan = true;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn manual_peer_requires_an_ip_or_hostname_and_port() {
        assert_eq!(
            parse_manual_peer("10.1.2.3:8080").unwrap(),
            PeerAddress::Socket("10.1.2.3:8080".parse().unwrap())
        );
        assert_eq!(
            parse_manual_peer("[fd7a:115c:a1e0::1]:9100").unwrap(),
            PeerAddress::Socket("[fd7a:115c:a1e0::1]:9100".parse().unwrap())
        );
        assert_eq!(
            parse_manual_peer("livingroom-ms-7e51:8080").unwrap(),
            PeerAddress::HostPort {
                host: "livingroom-ms-7e51".into(),
                port: 8080,
            }
        );
        assert_eq!(
            parse_manual_peer("gamingpc.tail1234.ts.net:8080").unwrap(),
            PeerAddress::HostPort {
                host: "gamingpc.tail1234.ts.net".into(),
                port: 8080,
            }
        );
        assert_eq!(
            parse_manual_peer("GamingPC.tail1234.ts.net.:8080").unwrap(),
            PeerAddress::HostPort {
                host: "gamingpc.tail1234.ts.net".into(),
                port: 8080,
            }
        );
        assert_eq!(
            parse_manual_peer("http://livingroom-ms-7e51:8080/").unwrap(),
            PeerAddress::HostPort {
                host: "livingroom-ms-7e51".into(),
                port: 8080,
            }
        );
        assert_eq!(
            parse_manual_peer("https://10.1.2.3:8080///").unwrap(),
            PeerAddress::Socket("10.1.2.3:8080".parse().unwrap())
        );

        assert!(parse_manual_peer("0.0.0.0:8080").is_err());
        assert!(parse_manual_peer("10.1.2.3:0").is_err());
        assert!(parse_manual_peer("999.999.999.999:8080").is_err());
        assert!(parse_manual_peer("livingroom-ms-7e51").is_err());
        assert!(parse_manual_peer("http://host:8080/path").is_err());
        assert!(parse_manual_peer("").is_err());
        assert!(parse_manual_peer("-badhost:8080").is_err());
    }

    #[tokio::test]
    async fn localhost_peer_address_resolves() {
        let parsed = parse_manual_peer("http://localhost:8080/").unwrap();
        let addrs = parsed.resolve().await.unwrap();
        assert!(!addrs.is_empty());
        assert!(addrs.iter().all(|a| a.port() == 8080));
    }

    const BASE_CONFIG: &str = r#"
[node]
name = "n"
[gateway]
bind_addr = "127.0.0.1:8080"
request_timeout_secs = 30
max_request_body_bytes = 1024
[discovery]
enabled = false
broadcast_port = 9101
broadcast_interval_secs = 5
peer_timeout_secs = 30
[scheduling]
profile = "balanced"
concurrency_limit_per_node = 1
excluded_nodes = []
manual_priorities = []
[vram]
safety_margin_bytes = 1
load_timeout_secs = 10
unload_timeout_secs = 10
[auth]
enabled = false
trusted_nodes = []
[hardware]
telemetry_interval_ms = 1000
"#;

    #[test]
    fn external_mcp_servers_parse_with_defaults() {
        let toml = format!(
            "{BASE_CONFIG}\n[[mcp.external_servers]]\nname = \"tim-mcp-bridge\"\nprefix = \"tim\"\nurl = \"http://127.0.0.1:8765/mcp\"\n"
        );
        let cfg = Config::load_str(&toml).unwrap();
        let server = &cfg.mcp.external_servers[0];
        assert_eq!(server.name, "tim-mcp-bridge");
        assert!(server.enabled);
        assert_eq!(server.transport, "auto");
        assert_eq!(server.default_tier, "mutating");
        assert_eq!(server.timeout_secs, 30);
        assert_eq!(server.catalog_ttl_secs, 60);
        assert!(server.auth_token_env.is_none());
        assert!(server.denylist.is_empty());
    }

    #[test]
    fn legacy_config_without_mcp_table_still_loads() {
        let cfg = Config::load_str(BASE_CONFIG).unwrap();
        assert!(cfg.mcp.external_servers.is_empty());
    }

    #[test]
    fn duplicate_prefix_and_bad_slug_are_refused() {
        let toml = format!(
            "{BASE_CONFIG}\n\
             [[mcp.external_servers]]\nname = \"a\"\nprefix = \"tim\"\nurl = \"http://127.0.0.1:1/mcp\"\n\
             [[mcp.external_servers]]\nname = \"b\"\nprefix = \"tim\"\nurl = \"http://127.0.0.1:2/mcp\"\n"
        );
        assert!(Config::load_str(&toml).is_err());

        let bad_slug = format!(
            "{BASE_CONFIG}\n\
             [[mcp.external_servers]]\nname = \"a\"\nprefix = \"Tim!\"\nurl = \"http://127.0.0.1:1/mcp\"\n"
        );
        assert!(Config::load_str(&bad_slug).is_err());
    }

    #[test]
    fn external_server_limits_must_be_positive() {
        let toml = format!(
            "{BASE_CONFIG}\n\
             [[mcp.external_servers]]\nname = \"a\"\nprefix = \"tim\"\nurl = \"http://127.0.0.1:1/mcp\"\ntimeout_secs = 0\n"
        );
        assert!(Config::load_str(&toml).is_err());
    }
}
