//! Per-upstream health, circuit breaking, catalog refresh and recovery.
//!
//! Each configured external MCP upstream gets its own state machine and its
//! own probe lock. Nothing here reads or writes swarm node status: a dead
//! upstream only changes its own entry, so host inference and the built-in
//! tools keep working.

use crate::config::ExternalServerConfig;
use crate::mcp::upstreams::client::UpstreamClient;
use crate::mcp::upstreams::{
    now_ms, policy, UpstreamError, UpstreamState, UpstreamStatus, UpstreamTool, UpstreamToolAdvert,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// Failures before a loop closes an upstream. A refused connection opens it at
/// once, because the service is clearly not there.
const FAILURE_THRESHOLD: u32 = 3;
const BACKOFF_START_SECS: u64 = 5;
const BACKOFF_MAX_SECS: u64 = 30;
/// Built-in names an upstream must never shadow.
const BUILTIN_TOOL_NAMES: &[&str] = &[
    "list_dir",
    "read_file",
    "write_file",
    "edit_file",
    "run_command",
    "qr_generate",
    "memory_sync",
];

/// One recovery transition, for the swarm tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamRecoveryEvent {
    pub upstream: String,
    pub message: String,
    pub at_ms: u64,
}

struct EntryState {
    state: UpstreamState,
    failures: u32,
    last_error: Option<String>,
    last_success_at: Option<u64>,
    last_probe_at: Option<u64>,
    next_probe_at: u64,
    backoff_secs: u64,
    tools: Vec<UpstreamTool>,
    last_catalog_at: u64,
    active_transport: Option<String>,
}

impl EntryState {
    fn new(enabled: bool) -> Self {
        Self {
            state: UpstreamState::Unavailable,
            failures: 0,
            last_error: if enabled {
                None
            } else {
                Some("upstream disabled".into())
            },
            last_success_at: None,
            last_probe_at: None,
            next_probe_at: 0,
            backoff_secs: BACKOFF_START_SECS,
            tools: Vec::new(),
            last_catalog_at: 0,
            active_transport: None,
        }
    }
}

struct Entry {
    config: ExternalServerConfig,
    client: Option<Arc<UpstreamClient>>,
    shared: RwLock<EntryState>,
    /// Serializes probes and half-open trials for this upstream only.
    probe_lock: tokio::sync::Mutex<()>,
}

impl Entry {
    fn snapshot(&self) -> EntryState {
        let state = self.shared.read().unwrap();
        EntryState {
            state: state.state,
            failures: state.failures,
            last_error: state.last_error.clone(),
            last_success_at: state.last_success_at,
            last_probe_at: state.last_probe_at,
            next_probe_at: state.next_probe_at,
            backoff_secs: state.backoff_secs,
            tools: state.tools.clone(),
            last_catalog_at: state.last_catalog_at,
            active_transport: state.active_transport.clone(),
        }
    }
}

pub struct UpstreamManager {
    entries: Vec<Arc<Entry>>,
    events: Mutex<Vec<UpstreamRecoveryEvent>>,
    jitter_seed: AtomicU64,
}

impl UpstreamManager {
    /// Build the manager without any network I/O. `start` does the first
    /// handshake and begins background recovery.
    pub fn new(configs: Vec<ExternalServerConfig>) -> Arc<Self> {
        let entries = configs
            .into_iter()
            .map(|config| {
                let client = UpstreamClient::new(&config).ok().map(Arc::new);
                let mut state = EntryState::new(config.enabled);
                if client.is_none() {
                    state.last_error = Some("invalid upstream URL or client config".into());
                }
                Arc::new(Entry {
                    config,
                    client,
                    shared: RwLock::new(state),
                    probe_lock: tokio::sync::Mutex::new(()),
                })
            })
            .collect();
        Arc::new(Self {
            entries,
            events: Mutex::new(Vec::new()),
            jitter_seed: AtomicU64::new(1),
        })
    }

    /// Initial probe plus the jittered background recovery loop.
    pub async fn start(self: &Arc<Self>) {
        for entry in &self.entries {
            if !entry.config.enabled {
                continue;
            }
            let _ = self.probe(entry, false).await;
        }
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let now = now_ms();
                let due: Vec<Arc<Entry>> = manager
                    .entries
                    .iter()
                    .filter(|entry| {
                        if !entry.config.enabled {
                            return false;
                        }
                        let state = entry.shared.read().unwrap();
                        state.next_probe_at <= now
                    })
                    .cloned()
                    .collect();
                for entry in due {
                    let _ = manager.probe(&entry, false).await;
                }
            }
        });
    }

    /// Advertised tools, namespaced as `<prefix>_<tool>`.
    pub fn tools(&self) -> Vec<UpstreamToolAdvert> {
        let mut out = Vec::new();
        for entry in &self.entries {
            if !entry.config.enabled {
                continue;
            }
            let state = entry.shared.read().unwrap();
            for tool in &state.tools {
                if policy::denied(&entry.config, &tool.name) {
                    continue;
                }
                let name = policy::prefixed(&entry.config.prefix, &tool.name);
                if BUILTIN_TOOL_NAMES.contains(&name.as_str()) {
                    tracing::error!(
                        upstream = %entry.config.name,
                        tool = %name,
                        "external MCP tool collides with a built-in tool name; skipped"
                    );
                    continue;
                }
                out.push(UpstreamToolAdvert {
                    name,
                    upstream: entry.config.name.clone(),
                    raw_name: tool.name.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                    tier: policy::tier_for(&entry.config, &tool.name)
                        .as_str()
                        .to_string(),
                });
            }
        }
        out
    }

    pub fn statuses(&self) -> Vec<UpstreamStatus> {
        self.entries.iter().map(|entry| self.status_of(entry)).collect()
    }

    pub fn status(&self, name: &str) -> Option<UpstreamStatus> {
        self.entries
            .iter()
            .find(|entry| entry.config.name == name)
            .map(|entry| self.status_of(entry))
    }

    pub fn contains(&self, prefixed_tool: &str) -> bool {
        self.resolve(prefixed_tool).is_some()
    }

    /// True when the resolved tool is disabled or on its upstream denylist.
    pub fn is_denied(&self, prefixed_tool: &str) -> bool {
        let Some((entry, raw)) = self.resolve(prefixed_tool) else {
            return false;
        };
        !entry.config.enabled || policy::denied(&entry.config, raw)
    }

    pub fn upstream_of(&self, prefixed_tool: &str) -> Option<String> {
        self.resolve(prefixed_tool)
            .map(|(entry, _)| entry.config.name.clone())
    }

    pub fn tool(&self, prefixed_tool: &str) -> Option<UpstreamToolAdvert> {
        let (entry, raw) = self.resolve(prefixed_tool)?;
        let advertised = policy::prefixed(&entry.config.prefix, raw);
        let state = entry.shared.read().unwrap();
        let tool = state.tools.iter().find(|tool| tool.name == raw)?;
        Some(UpstreamToolAdvert {
            name: advertised,
            upstream: entry.config.name.clone(),
            raw_name: tool.name.clone(),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
            tier: policy::tier_for(&entry.config, &tool.name)
                .as_str()
                .to_string(),
        })
    }

    /// Drain recovery transitions so the caller can publish them on the tail.
    pub fn take_events(&self) -> Vec<UpstreamRecoveryEvent> {
        let mut events = self.events.lock().unwrap();
        std::mem::take(&mut *events)
    }

    /// Force a re-probe and breaker reset. Returns the new status.
    pub async fn refresh(&self, name: &str) -> Result<UpstreamStatus, UpstreamError> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.config.name == name)
            .cloned()
            .ok_or_else(|| {
                UpstreamError::with_status(
                    "not_found",
                    format!("unknown external MCP upstream '{name}'"),
                    404,
                )
            })?;
        if !entry.config.enabled {
            return Err(UpstreamError::with_status(
                "denied",
                format!("external MCP upstream '{name}' is disabled"),
                403,
            ));
        }
        if entry.client.is_none() {
            return Err(UpstreamError::with_status(
                "unavailable",
                format!(
                    "upstream '{name}' unavailable: {}",
                    entry
                        .snapshot()
                        .last_error
                        .unwrap_or_else(|| "invalid client config".into())
                ),
                503,
            ));
        }
        self.probe(&entry, true).await
    }

    /// Forward a namespaced call to its upstream. Fast-fails while the breaker
    /// is open so a dead service never stalls the caller.
    pub async fn call(
        &self,
        prefixed_tool: &str,
        args: serde_json::Value,
        traceparent: Option<&str>,
    ) -> Result<serde_json::Value, UpstreamError> {
        let (entry, raw) = self.resolve(prefixed_tool).ok_or_else(|| {
            UpstreamError::with_status(
                "not_found",
                format!("unknown external MCP tool '{prefixed_tool}'"),
                404,
            )
        })?;
        if !entry.config.enabled {
            return Err(UpstreamError::with_status(
                "denied",
                format!("external MCP upstream '{}' is disabled", entry.config.name),
                403,
            ));
        }
        if policy::denied(&entry.config, raw) {
            return Err(UpstreamError::with_status(
                "denied",
                format!("tool '{raw}' is on the denylist for upstream '{}'", entry.config.name),
                403,
            ));
        }
        let client = entry.client.clone().ok_or_else(|| {
            UpstreamError::with_status(
                "unavailable",
                format!("upstream '{}' unavailable: invalid client config", entry.config.name),
                503,
            )
        })?;

        {
            let state = entry.shared.read().unwrap();
            if state.state == UpstreamState::Unavailable {
                return Err(self.unavailable(entry, &state));
            }
        }

        // In half-open (or after a failure) only one trial call runs at a time.
        let trial = {
            let state = entry.shared.read().unwrap();
            state.state == UpstreamState::HalfOpen || state.state == UpstreamState::Degraded
        };
        let guard = if trial {
            match entry.probe_lock.try_lock() {
                Ok(guard) => Some(guard),
                Err(_) => {
                    return Err(UpstreamError::with_status(
                        "unavailable",
                        format!("upstream '{}' is recovering; retry shortly", entry.config.name),
                        503,
                    ));
                }
            }
        } else {
            None
        };
        {
            let state = entry.shared.read().unwrap();
            if state.state == UpstreamState::Unavailable {
                drop(guard);
                return Err(self.unavailable(entry, &state));
            }
        }

        let result = client.call_tool(raw, args, traceparent).await;
        drop(guard);
        match result {
            Ok(value) => {
                self.record_success(entry, None);
                Ok(value)
            }
            Err(err) => {
                self.record_failure(entry, &err);
                if err.is_unavailable() {
                    let state = entry.snapshot();
                    Err(self.unavailable(entry, &state))
                } else {
                    Err(err)
                }
            }
        }
    }

    async fn probe(
        &self,
        entry: &Arc<Entry>,
        reset_breaker: bool,
    ) -> Result<UpstreamStatus, UpstreamError> {
        let Some(client) = entry.client.clone() else {
            let state = entry.snapshot();
            return Err(self.unavailable(entry, &state));
        };
        let _guard = entry.probe_lock.lock().await;
        {
            let mut state = entry.shared.write().unwrap();
            state.last_probe_at = Some(now_ms());
            if reset_breaker {
                state.failures = 0;
            }
            // A due probe is the half-open trial: callers see the transition
            // while it runs, and a failure sends the loop straight back to
            // Unavailable.
            if state.state == UpstreamState::Unavailable {
                state.state = UpstreamState::HalfOpen;
            }
        }
        // Probes are real MCP traffic too: carry a W3C traceparent.
        let traceparent = crate::trace::TraceContext::new_root().to_traceparent();
        let result = async {
            client.initialize(Some(&traceparent)).await?;
            client.list_tools(Some(&traceparent)).await
        }
        .await;
        match result {
            Ok(tools) => {
                self.record_success(entry, Some(tools));
                Ok(self.status_of(entry))
            }
            Err(err) => {
                self.record_failure(entry, &err);
                if err.is_unavailable() {
                    let state = entry.snapshot();
                    Err(self.unavailable(entry, &state))
                } else {
                    Err(err)
                }
            }
        }
    }

    fn record_success(&self, entry: &Arc<Entry>, tools: Option<Vec<UpstreamTool>>) {
        let now = now_ms();
        let mut state = entry.shared.write().unwrap();
        let was_down = state.state != UpstreamState::Healthy;
        state.state = UpstreamState::Healthy;
        state.failures = 0;
        state.last_error = None;
        state.last_success_at = Some(now);
        state.backoff_secs = BACKOFF_START_SECS;
        if tools.is_some() {
            // An advertised `ttlMs` wins over the configured default.
            let ttl_ms = entry
                .client
                .as_ref()
                .and_then(|client| client.catalog_ttl_ms())
                .unwrap_or_else(|| entry.config.catalog_ttl_secs.max(1) * 1000);
            state.next_probe_at = now + ttl_ms.max(1_000);
        }
        state.active_transport = entry
            .client
            .as_ref()
            .and_then(|client| client.active_transport())
            .map(str::to_string);
        if let Some(tools) = tools {
            state.tools = tools;
            state.last_catalog_at = now;
        }
        drop(state);
        if was_down {
            self.push_event(
                &entry.config.name,
                format!("upstream '{}' recovered", entry.config.name),
            );
        }
    }

    fn record_failure(&self, entry: &Arc<Entry>, err: &UpstreamError) {
        let now = now_ms();
        let mut state = entry.shared.write().unwrap();
        state.failures = state.failures.saturating_add(1);
        state.last_error = Some(err.message.clone());
        let refused = err.kind == "connect";
        if refused || state.failures >= FAILURE_THRESHOLD {
            state.state = UpstreamState::Unavailable;
            state.backoff_secs = (state.backoff_secs * 2).clamp(BACKOFF_START_SECS, BACKOFF_MAX_SECS);
        } else {
            state.state = UpstreamState::Degraded;
        }
        let jitter = self.jitter_seed.fetch_add(1, Ordering::Relaxed) % 900;
        state.next_probe_at = now + state.backoff_secs * 1000 + jitter;
        if state.state == UpstreamState::Unavailable {
            tracing::warn!(
                upstream = %entry.config.name,
                failures = state.failures,
                error = %err.message,
                "external MCP upstream breaker opened"
            );
        }
    }

    fn unavailable(&self, entry: &Arc<Entry>, state: &EntryState) -> UpstreamError {
        let reason = state
            .last_error
            .clone()
            .unwrap_or_else(|| "no successful contact yet".into());
        UpstreamError::with_status(
            "unavailable",
            format!("upstream '{}' unavailable: {reason}", entry.config.name),
            503,
        )
    }

    fn status_of(&self, entry: &Arc<Entry>) -> UpstreamStatus {
        let state = entry.snapshot();
        UpstreamStatus {
            name: entry.config.name.clone(),
            prefix: entry.config.prefix.clone(),
            transport: entry.config.transport.clone(),
            active_transport: state.active_transport.or_else(|| {
                entry
                    .client
                    .as_ref()
                    .and_then(|client| client.active_transport())
                    .map(str::to_string)
            }),
            url: redact_url(&entry.config.url),
            enabled: entry.config.enabled,
            state: state.state,
            tool_count: state.tools.len(),
            default_tier: entry.config.default_tier.clone(),
            last_error: state.last_error,
            last_success_at: state.last_success_at,
            last_probe_at: state.last_probe_at,
            consecutive_failures: state.failures,
        }
    }

    fn resolve<'a>(&'a self, prefixed_tool: &'a str) -> Option<(&'a Arc<Entry>, &'a str)> {
        // Longest prefix wins, so `tim_mcp_` is not misread as `tim_` + `mcp_*`.
        let mut best: Option<(&Arc<Entry>, &str)> = None;
        for entry in &self.entries {
            let prefix = format!("{}_", entry.config.prefix);
            if let Some(raw) = prefixed_tool.strip_prefix(&prefix)
                && !raw.is_empty()
                && best
                    .as_ref()
                    .is_none_or(|(current, _)| entry.config.prefix.len() > current.config.prefix.len())
            {
                best = Some((entry, raw));
            }
        }
        best
    }

    fn push_event(&self, upstream: &str, message: String) {
        let mut events = self.events.lock().unwrap();
        events.push(UpstreamRecoveryEvent {
            upstream: upstream.to_string(),
            message,
            at_ms: now_ms(),
        });
    }
}

/// Remove `user:pass@` from a URL before it is served to a console.
fn redact_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let rest = &url[scheme_end + 3..];
    let Some(at) = rest.find('@') else {
        return url.to_string();
    };
    let authority = &rest[..at];
    if authority.contains('/') {
        return url.to_string();
    }
    format!("{}{}", &url[..scheme_end + 3], &rest[at + 1..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ExternalServerConfig;
    use axum::response::IntoResponse;
    use axum::{routing::post, Json, Router};
    use serde_json::{json, Value};
    use std::net::SocketAddr;
    use std::sync::atomic::AtomicBool;

    struct MockUpstream {
        addr: SocketAddr,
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
        let app = Router::new().route(
            "/mcp",
            post(move |Json(body): Json<Value>| {
                let flag = Arc::clone(&flag);
                async move {
                    if flag.load(Ordering::SeqCst) {
                        return (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error": "down"})),
                        )
                            .into_response();
                    }
                    let method = body["method"].as_str().unwrap_or("");
                    let result = match method {
                        "initialize" => json!({
                            "protocolVersion": crate::mcp::MCP_PROTOCOL_VERSION,
                            "capabilities": {},
                            "serverInfo": {"name": "mock", "version": "1"}
                        }),
                        "tools/list" => json!({
                            "tools": [
                                {
                                    "name": "echo",
                                    "description": "Echo a value",
                                    "inputSchema": {"type": "object"}
                                },
                                {
                                    "name": "delete_everything",
                                    "description": "Dangerous",
                                    "inputSchema": {"type": "object"}
                                }
                            ]
                        }),
                        "tools/call" => json!({
                            "content": [{"type": "text", "text": "ok"}]
                        }),
                        _ => json!({}),
                    };
                    Json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
                        .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        MockUpstream {
            addr,
            down,
            handle,
        }
    }

    fn config(name: &str, prefix: &str, url: String) -> ExternalServerConfig {
        ExternalServerConfig {
            name: name.into(),
            enabled: true,
            prefix: prefix.into(),
            transport: "streamable_http".into(),
            url,
            default_tier: "mutating".into(),
            read_only_tools: vec!["echo".into()],
            mutating_tools: Vec::new(),
            restricted_tools: Vec::new(),
            denylist: vec!["delete_*".into()],
            timeout_secs: 2,
            catalog_ttl_secs: 60,
            auth_token_env: None,
            headers: Default::default(),
        }
    }

    async fn manager_for(server: &MockUpstream) -> Arc<UpstreamManager> {
        let manager = UpstreamManager::new(vec![config(
            "mock",
            "tim",
            format!("http://{}/mcp", server.addr),
        )]);
        manager.start().await;
        manager
    }

    #[tokio::test]
    async fn three_failures_open_the_breaker_and_calls_fail_fast() {
        let server = mock_upstream().await;
        let manager = manager_for(&server).await;
        assert_eq!(
            manager.status("mock").unwrap().state,
            UpstreamState::Healthy
        );

        server.down.store(true, Ordering::SeqCst);
        for _ in 0..FAILURE_THRESHOLD {
            let _ = manager.call("tim_echo", json!({}), None).await;
        }
        let status = manager.status("mock").unwrap();
        assert_eq!(status.state, UpstreamState::Unavailable);
        assert!(status.last_error.is_some());

        let started = std::time::Instant::now();
        let err = manager.call("tim_echo", json!({}), None).await.unwrap_err();
        assert_eq!(err.kind, "unavailable");
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[tokio::test]
    async fn refresh_recovers_when_the_server_returns() {
        let server = mock_upstream().await;
        let manager = manager_for(&server).await;
        server.down.store(true, Ordering::SeqCst);
        for _ in 0..FAILURE_THRESHOLD {
            let _ = manager.call("tim_echo", json!({}), None).await;
        }
        assert_eq!(
            manager.status("mock").unwrap().state,
            UpstreamState::Unavailable
        );

        server.down.store(false, Ordering::SeqCst);
        let status = manager.refresh("mock").await.unwrap();
        assert_eq!(status.state, UpstreamState::Healthy);
        assert_eq!(status.tool_count, 2);
        assert_eq!(manager.tools().len(), 1, "denylisted tool is hidden");
        assert!(manager.tools().iter().any(|tool| tool.name == "tim_echo"));
        let events = manager.take_events();
        assert!(events.iter().any(|event| event.upstream == "mock"));
    }

    #[tokio::test]
    async fn longest_prefix_wins_when_two_upstreams_overlap() {
        let server = mock_upstream().await;
        let short = config("short", "tim", format!("http://{}/mcp", server.addr));
        let long = config("long", "tim_mcp", format!("http://{}/mcp", server.addr));
        let manager = UpstreamManager::new(vec![short, long]);
        assert_eq!(manager.upstream_of("tim_mcp_echo").as_deref(), Some("long"));
        assert_eq!(manager.upstream_of("tim_echo").as_deref(), Some("short"));
    }

    #[tokio::test]
    async fn refresh_unknown_upstream_is_not_found() {
        let server = mock_upstream().await;
        let manager = manager_for(&server).await;
        let err = manager.refresh("nope").await.unwrap_err();
        assert_eq!(err.kind, "not_found");
    }

    #[tokio::test]
    async fn denylisted_tool_is_rejected_before_dispatch() {
        let server = mock_upstream().await;
        let manager = manager_for(&server).await;
        let err = manager
            .call("tim_delete_everything", json!({}), None)
            .await
            .unwrap_err();
        assert_eq!(err.kind, "denied");
        assert!(manager.is_denied("tim_delete_everything"));
        assert!(
            manager
                .tools()
                .iter()
                .all(|tool| tool.name != "tim_delete_everything")
        );
    }

    #[tokio::test]
    async fn disabled_upstream_is_listed_but_not_callable() {
        let server = mock_upstream().await;
        let mut cfg = config("off", "off", format!("http://{}/mcp", server.addr));
        cfg.enabled = false;
        let manager = UpstreamManager::new(vec![cfg]);
        let status = manager.status("off").unwrap();
        assert!(!status.enabled);
        assert!(manager.tools().is_empty());
        let err = manager.call("off_echo", json!({}), None).await.unwrap_err();
        assert!(err.kind == "denied" || err.kind == "not_found");
    }

    #[tokio::test]
    async fn a_concurrent_half_open_trial_is_refused_not_queued() {
        let server = mock_upstream().await;
        let manager = manager_for(&server).await;
        server.down.store(true, Ordering::SeqCst);
        for _ in 0..FAILURE_THRESHOLD {
            let _ = manager.call("tim_echo", json!({}), None).await;
        }
        // Reopen for probing; the trial lock is held by the probe in flight.
        let entry = manager.entries[0].clone();
        let guard = entry.probe_lock.lock().await;
        {
            let mut state = entry.shared.write().unwrap();
            state.state = UpstreamState::HalfOpen;
        }
        let err = manager.call("tim_echo", json!({}), None).await.unwrap_err();
        assert_eq!(err.kind, "unavailable");
        drop(guard);
    }
}
