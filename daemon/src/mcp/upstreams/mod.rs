//! Configurable external MCP upstreams.
//!
//! An upstream is an independent network service (for example
//! `tim-mcp-bridge` on `http://127.0.0.1:8765/mcp`). The daemon never starts
//! or stops its process. It owns one transport client (`client`), one tier and
//! namespace policy (`policy`), and one isolated health state machine
//! (`manager`) per configured upstream.

pub mod client;
pub mod manager;
pub mod policy;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

/// Health state of one upstream. Independent of the host node's own state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamState {
    Healthy,
    Degraded,
    Unavailable,
    HalfOpen,
}

impl UpstreamState {
    pub fn as_str(self) -> &'static str {
        match self {
            UpstreamState::Healthy => "healthy",
            UpstreamState::Degraded => "degraded",
            UpstreamState::Unavailable => "unavailable",
            UpstreamState::HalfOpen => "half_open",
        }
    }
}

/// One tool discovered from an upstream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpstreamTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: Value,
}

/// A tool as advertised by the local node: namespaced name plus its upstream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpstreamToolAdvert {
    /// Namespaced name, `<prefix>_<tool>`.
    pub name: String,
    /// Configured upstream name.
    pub upstream: String,
    /// Name on the upstream server.
    pub raw_name: String,
    pub description: String,
    pub input_schema: Value,
    /// `read_only` | `mutating` | `restricted`.
    pub tier: String,
}

/// Public status for one upstream (`GET /api/mcp/upstreams`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamStatus {
    pub name: String,
    pub prefix: String,
    /// Configured transport: `auto` | `streamable_http` | `sse`.
    pub transport: String,
    /// Transport actually in use after negotiation.
    pub active_transport: Option<String>,
    /// URL with credentials removed.
    pub url: String,
    pub enabled: bool,
    pub state: UpstreamState,
    pub tool_count: usize,
    pub default_tier: String,
    pub last_error: Option<String>,
    pub last_success_at: Option<u64>,
    pub last_probe_at: Option<u64>,
    pub consecutive_failures: u32,
}

/// Structured upstream failure. `kind` is stable, so callers can map it to an
/// HTTP status or a tail event without parsing the message.
#[derive(Debug, Clone)]
pub struct UpstreamError {
    pub kind: &'static str,
    pub message: String,
    pub status: Option<u16>,
}

impl UpstreamError {
    pub fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            status: None,
        }
    }

    pub fn with_status(kind: &'static str, message: impl Into<String>, status: u16) -> Self {
        Self {
            kind,
            message: message.into(),
            status: Some(status),
        }
    }

    /// True when the upstream itself is missing, not answering, or too slow.
    pub fn is_unavailable(&self) -> bool {
        matches!(self.kind, "connect" | "timeout" | "unavailable")
    }

    pub fn exit_code(&self) -> u16 {
        match self.kind {
            "not_found" => 404,
            "denied" => 403,
            "unavailable" => 503,
            "timeout" => 504,
            _ => self.status.unwrap_or(502),
        }
    }
}

impl std::fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for UpstreamError {}

/// Milliseconds since the Unix epoch, for status timestamps.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
