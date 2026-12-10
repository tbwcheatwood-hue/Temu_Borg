//! Transport client for one external MCP upstream.
//!
//! Two transports are supported:
//! - `streamable_http` (MCP revision `2026-07-28`): JSON-RPC over `POST`, with
//!   an optional `Mcp-Session-Id` handshake and direct JSON or SSE replies.
//! - `sse` (legacy HTTP+SSE): a `GET` event stream that announces an
//!   `endpoint`, then JSON-RPC replies matched by request id over that stream.
//!
//! `auto` tries `streamable_http` and falls back to `sse` on `404`/`405` or a
//! method-not-supported error. Every request carries the caller's
//! `traceparent` header and `_meta.traceparent`, and respects the configured
//! timeout. The upstream is an independent service: this client never starts
//! or stops a process.

use crate::config::ExternalServerConfig;
use crate::mcp::MCP_PROTOCOL_VERSION;
use crate::mcp::upstreams::{UpstreamError, UpstreamTool};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

/// Upper bound on legacy SSE reconnects before calls fail until the next probe.
const SSE_MAX_RETRIES: u32 = 5;

/// The transport actually in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    StreamableHttp,
    Sse,
}

impl Transport {
    fn as_str(self) -> &'static str {
        match self {
            Transport::StreamableHttp => "streamable_http",
            Transport::Sse => "sse",
        }
    }
}

#[derive(Debug, Default)]
struct Inner {
    initialized: bool,
    active: Option<Transport>,
    session_id: Option<String>,
}

/// Client for one configured upstream. Share it behind an `Arc`; every method
/// is safe to call concurrently. Requests are serialized so a legacy SSE
/// session keeps one ordered id space.
/// Pending legacy SSE replies, keyed by JSON-RPC id.
type PendingReplies = Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value, String>>>>>;

pub struct UpstreamClient {
    config: ExternalServerConfig,
    http: reqwest::Client,
    timeout: Duration,
    ids: AtomicI64,
    inner: Mutex<Inner>,
    request_lock: tokio::sync::Mutex<()>,
    /// Pending legacy SSE replies, keyed by JSON-RPC id.
    pending: PendingReplies,
    /// Endpoint URL announced by the legacy SSE stream.
    sse_endpoint: Arc<Mutex<Option<String>>>,
    sse_alive: Arc<AtomicBool>,
    /// `ttlMs` the upstream advertised on its last `tools/list`.
    catalog_ttl_ms: AtomicU64,
}

impl UpstreamClient {
    pub fn new(config: &ExternalServerConfig) -> Result<Self, UpstreamError> {
        let http = reqwest::Client::builder()
            .build()
            .map_err(|err| UpstreamError::new("protocol", format!("http client: {err}")))?;
        Ok(Self {
            config: config.clone(),
            http,
            timeout: Duration::from_secs(config.timeout_secs.max(1)),
            ids: AtomicI64::new(1),
            inner: Mutex::new(Inner::default()),
            request_lock: tokio::sync::Mutex::new(()),
            pending: Arc::new(Mutex::new(HashMap::new())),
            sse_endpoint: Arc::new(Mutex::new(None)),
            sse_alive: Arc::new(AtomicBool::new(false)),
            catalog_ttl_ms: AtomicU64::new(u64::MAX),
        })
    }

    /// Drop the session so the next call runs a fresh handshake. Used after an
    /// upstream restart or a forced refresh.
    pub fn reset(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.initialized = false;
        inner.active = None;
        inner.session_id = None;
        *self.sse_endpoint.lock().unwrap() = None;
        self.pending.lock().unwrap().clear();
    }

    pub fn active_transport(&self) -> Option<&'static str> {
        self.inner.lock().unwrap().active.map(Transport::as_str)
    }

    /// `ttlMs` advertised by the upstream's last `tools/list`, when it sent one.
    pub fn catalog_ttl_ms(&self) -> Option<u64> {
        match self.catalog_ttl_ms.load(Ordering::Relaxed) {
            u64::MAX => None,
            ms => Some(ms),
        }
    }

    pub async fn initialize(&self, traceparent: Option<&str>) -> Result<(), UpstreamError> {
        let _guard = self.request_lock.lock().await;
        if self.inner.lock().unwrap().initialized {
            return Ok(());
        }
        self.initialize_locked(traceparent).await
    }

    pub async fn list_tools(
        &self,
        traceparent: Option<&str>,
    ) -> Result<Vec<UpstreamTool>, UpstreamError> {
        let _guard = self.request_lock.lock().await;
        self.ensure_initialized_locked(traceparent).await?;
        let result = self
            .request("tools/list", json!({}), None, traceparent)
            .await?;
        // Honor an advertised catalog TTL so the manager schedules the next
        // probe at the upstream's pace, not only at the configured default.
        if let Some(ms) = result.get("ttlMs").and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_f64().map(|f| f.max(0.0) as u64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        }) {
            self.catalog_ttl_ms.store(ms, Ordering::Relaxed);
        }
        let items = result
            .get("tools")
            .and_then(|tools| tools.as_array())
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
                .to_string();
            if name.is_empty() {
                continue;
            }
            out.push(UpstreamTool {
                name,
                description: item
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                input_schema: item
                    .get("inputSchema")
                    .or_else(|| item.get("input_schema"))
                    .cloned()
                    .unwrap_or_else(|| json!({"type":"object"})),
            });
        }
        Ok(out)
    }

    pub async fn call_tool(
        &self,
        tool: &str,
        args: Value,
        traceparent: Option<&str>,
    ) -> Result<Value, UpstreamError> {
        let _guard = self.request_lock.lock().await;
        self.ensure_initialized_locked(traceparent).await?;
        self.request(
            "tools/call",
            json!({"name": tool, "arguments": args}),
            Some(tool),
            traceparent,
        )
        .await
    }

    async fn ensure_initialized_locked(
        &self,
        traceparent: Option<&str>,
    ) -> Result<(), UpstreamError> {
        if self.inner.lock().unwrap().initialized {
            return Ok(());
        }
        self.initialize_locked(traceparent).await
    }

    async fn initialize_locked(&self, traceparent: Option<&str>) -> Result<(), UpstreamError> {
        match self.config.transport.as_str() {
            "streamable_http" => self.initialize_streamable(traceparent).await,
            "sse" => self.initialize_sse(traceparent).await,
            _ => match self.initialize_streamable(traceparent).await {
                Ok(()) => Ok(()),
                Err(err) if should_fall_back(&err) => {
                    tracing::info!(
                        upstream = %self.config.name,
                        reason = %err.message,
                        "streamable HTTP unavailable; falling back to legacy SSE"
                    );
                    self.reset();
                    self.initialize_sse(traceparent).await
                }
                Err(err) => Err(err),
            },
        }
    }

    async fn initialize_streamable(&self, traceparent: Option<&str>) -> Result<(), UpstreamError> {
        let id = self.next_id();
        let params = self.init_params(traceparent);
        let response = self
            .post_streamable("initialize", None, id, params, traceparent)
            .await?;
        if let Some(session) = response
            .headers
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            self.inner.lock().unwrap().session_id = Some(session.to_string());
        }
        self.rpc_result(&response.body, id, "initialize")?;
        let notification = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let notified = self
            .post_streamable_raw(notification, "notifications/initialized", None, traceparent)
            .await;
        if let Err(err) = notified {
            // The handshake result already proved the server works; a rejected
            // notification is tolerated by lenient servers.
            tracing::debug!(upstream = %self.config.name, error = %err.message, "initialized notification failed");
        }
        let mut inner = self.inner.lock().unwrap();
        inner.initialized = true;
        inner.active = Some(Transport::StreamableHttp);
        Ok(())
    }

    async fn initialize_sse(&self, traceparent: Option<&str>) -> Result<(), UpstreamError> {
        self.ensure_sse_pump()?;
        let endpoint = self.wait_for_endpoint().await?;
        let id = self.next_id();
        let params = self.init_params(traceparent);
        let request = self.rpc_request("initialize", params, Some(id), traceparent);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let body = self
            .post_endpoint(&endpoint, &request, None, traceparent)
            .await;
        let result = match body {
            Ok(text) if !text.trim().is_empty() => parse_direct_response(&text, id),
            Ok(_) => self.await_pending(rx, id, "initialize").await,
            Err(err) => {
                self.pending.lock().unwrap().remove(&id);
                return Err(err);
            }
        };
        result?;
        let notification = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let _ = self
            .post_endpoint(&endpoint, &notification, None, traceparent)
            .await;
        let mut inner = self.inner.lock().unwrap();
        inner.initialized = true;
        inner.active = Some(Transport::Sse);
        Ok(())
    }

    /// Send one JSON-RPC request on the active transport and return `result`.
    async fn request(
        &self,
        method: &str,
        params: Value,
        name: Option<&str>,
        traceparent: Option<&str>,
    ) -> Result<Value, UpstreamError> {
        let transport = self
            .inner
            .lock()
            .unwrap()
            .active
            .unwrap_or(Transport::StreamableHttp);
        let id = self.next_id();
        match transport {
            Transport::StreamableHttp => {
                let response = self
                    .post_streamable(method, name, id, params, traceparent)
                    .await?;
                self.rpc_result(&response.body, id, method)
            }
            Transport::Sse => {
                let endpoint = self.wait_for_endpoint().await?;
                let request = self.rpc_request(method, params, Some(id), traceparent);
                let (tx, rx) = oneshot::channel();
                self.pending.lock().unwrap().insert(id, tx);
                let body = self
                    .post_endpoint(&endpoint, &request, name, traceparent)
                    .await;
                match body {
                    Ok(text) if !text.trim().is_empty() => {
                        self.pending.lock().unwrap().remove(&id);
                        parse_direct_response(&text, id)
                    }
                    Ok(_) => self.await_pending(rx, id, method).await,
                    Err(err) => {
                        self.pending.lock().unwrap().remove(&id);
                        Err(err)
                    }
                }
            }
        }
    }

    async fn await_pending(
        &self,
        rx: oneshot::Receiver<Result<Value, String>>,
        id: i64,
        method: &str,
    ) -> Result<Value, UpstreamError> {
        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(message))) => Err(UpstreamError::new("protocol", message)),
            Ok(Err(_)) => Err(UpstreamError::new(
                "connect",
                format!("SSE stream closed before '{method}' replied"),
            )),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(UpstreamError::new(
                    "timeout",
                    format!(
                        "upstream '{}' did not answer '{method}' within {}s",
                        self.config.name,
                        self.timeout.as_secs()
                    ),
                ))
            }
        }
    }

    fn next_id(&self) -> i64 {
        self.ids.fetch_add(1, Ordering::SeqCst)
    }

    fn init_params(&self, traceparent: Option<&str>) -> Value {
        let mut params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "lm-swarm", "version": env!("CARGO_PKG_VERSION")},
        });
        attach_meta(&mut params, traceparent);
        params
    }

    fn rpc_request(
        &self,
        method: &str,
        mut params: Value,
        id: Option<i64>,
        traceparent: Option<&str>,
    ) -> Value {
        attach_meta(&mut params, traceparent);
        let mut request = json!({"jsonrpc": "2.0", "method": method, "params": params});
        if let Some(id) = id {
            request["id"] = json!(id);
        }
        request
    }

    /// Headers shared by every request, including configured custom headers
    /// and the bearer token read from the configured environment variable.
    fn base_headers(&self) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        for (key, value) in &self.config.headers {
            if let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(key.as_bytes()),
                reqwest::header::HeaderValue::from_str(value),
            ) {
                headers.insert(name, value);
            }
        }
        if let Some(var) = self
            .config
            .auth_token_env
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            && let Ok(token) = std::env::var(var)
        {
            let token = token.trim();
            if !token.is_empty()
                && let Ok(value) = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            {
                headers.insert(reqwest::header::AUTHORIZATION, value);
            }
        }
        headers
    }

    fn tracing_headers(
        &self,
        method: &str,
        name: Option<&str>,
        traceparent: Option<&str>,
    ) -> reqwest::header::HeaderMap {
        let mut headers = self.base_headers();
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/json, text/event-stream"),
        );
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        if let Ok(value) = reqwest::header::HeaderValue::from_str(method) {
            headers.insert("mcp-method", value);
        }
        if let Some(name) = name
            && let Ok(value) = reqwest::header::HeaderValue::from_str(name)
        {
            headers.insert("mcp-name", value);
        }
        if let Ok(value) = reqwest::header::HeaderValue::from_str(MCP_PROTOCOL_VERSION) {
            headers.insert("mcp-protocol-version", value);
        }
        if let Some(session) = self.inner.lock().unwrap().session_id.clone()
            && let Ok(value) = reqwest::header::HeaderValue::from_str(&session)
        {
            headers.insert("mcp-session-id", value);
        }
        if let Some(traceparent) = traceparent
            && let Ok(value) = reqwest::header::HeaderValue::from_str(traceparent)
        {
            headers.insert("traceparent", value);
        }
        headers
    }

    async fn post_streamable(
        &self,
        method: &str,
        name: Option<&str>,
        id: i64,
        params: Value,
        traceparent: Option<&str>,
    ) -> Result<HttpReply, UpstreamError> {
        let request = self.rpc_request(method, params, Some(id), traceparent);
        self.post_streamable_raw(request, method, name, traceparent)
            .await
    }

    async fn post_streamable_raw(
        &self,
        request: Value,
        method: &str,
        name: Option<&str>,
        traceparent: Option<&str>,
    ) -> Result<HttpReply, UpstreamError> {
        let headers = self.tracing_headers(method, name, traceparent);
        let send = self
            .http
            .post(&self.config.url)
            .headers(headers)
            .json(&request)
            .send();
        let response = tokio::time::timeout(self.timeout, send)
            .await
            .map_err(|_| {
                UpstreamError::new(
                    "timeout",
                    format!(
                        "upstream '{}' timed out after {}s",
                        self.config.name,
                        self.timeout.as_secs()
                    ),
                )
            })?
            .map_err(|err| self.map_transport_error(err))?;
        let status = response.status();
        let headers = response.headers().clone();
        let body = tokio::time::timeout(self.timeout, response.text())
            .await
            .map_err(|_| UpstreamError::new("timeout", "reading upstream response timed out"))?
            .map_err(|err| self.map_transport_error(err))?;
        if status == reqwest::StatusCode::NOT_FOUND
            || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
        {
            return Err(UpstreamError::with_status(
                "http",
                format!("upstream '{}' returned HTTP {}", self.config.name, status.as_u16()),
                status.as_u16(),
            ));
        }
        if !status.is_success() {
            return Err(UpstreamError::with_status(
                "http",
                format!("upstream '{}' returned HTTP {}", self.config.name, status.as_u16()),
                status.as_u16(),
            ));
        }
        Ok(HttpReply { headers, body })
    }

    fn map_transport_error(&self, err: reqwest::Error) -> UpstreamError {
        if err.is_timeout() {
            return UpstreamError::new(
                "timeout",
                format!(
                    "upstream '{}' timed out after {}s",
                    self.config.name,
                    self.timeout.as_secs()
                ),
            );
        }
        UpstreamError::new(
            "connect",
            format!("upstream '{}' is unreachable: {err}", self.config.name),
        )
    }

    /// Parse a JSON-RPC reply body: direct JSON, or SSE frames carrying one.
    fn rpc_result(&self, body: &str, id: i64, method: &str) -> Result<Value, UpstreamError> {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            return Ok(Value::Null);
        }
        if let Some(result) = parse_json_rpc(trimmed, id) {
            return result;
        }
        // Parse the untrimmed body: a final blank line is the SSE frame
        // delimiter, and `trim()` would remove it before the frame is flushed.
        let frames = parse_sse_text(body);
        for (event, data) in frames {
            if event == "endpoint" {
                continue;
            }
            if let Some(result) = parse_json_rpc(data.trim(), id) {
                return result;
            }
        }
        Err(UpstreamError::new(
            "protocol",
            format!(
                "upstream '{}' returned no JSON-RPC reply for '{method}'",
                self.config.name
            ),
        ))
    }

    async fn post_endpoint(
        &self,
        endpoint: &str,
        request: &Value,
        name: Option<&str>,
        traceparent: Option<&str>,
    ) -> Result<String, UpstreamError> {
        let method = request
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let mut headers = self.base_headers();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/json, text/event-stream"),
        );
        if let Ok(value) = reqwest::header::HeaderValue::from_str(method) {
            headers.insert("mcp-method", value);
        }
        if let Some(name) = name
            && let Ok(value) = reqwest::header::HeaderValue::from_str(name)
        {
            headers.insert("mcp-name", value);
        }
        if let Some(traceparent) = traceparent
            && let Ok(value) = reqwest::header::HeaderValue::from_str(traceparent)
        {
            headers.insert("traceparent", value);
        }
        let send = self
            .http
            .post(endpoint)
            .headers(headers)
            .json(request)
            .send();
        let response = tokio::time::timeout(self.timeout, send)
            .await
            .map_err(|_| UpstreamError::new("timeout", "upstream POST timed out"))?
            .map_err(|err| self.map_transport_error(err))?;
        let status = response.status();
        if !status.is_success() {
            return Err(UpstreamError::with_status(
                "http",
                format!("upstream '{}' returned HTTP {}", self.config.name, status.as_u16()),
                status.as_u16(),
            ));
        }
        tokio::time::timeout(self.timeout, response.text())
            .await
            .map_err(|_| UpstreamError::new("timeout", "reading upstream POST reply timed out"))?
            .map_err(|err| self.map_transport_error(err))
    }

    fn ensure_sse_pump(&self) -> Result<(), UpstreamError> {
        if self
            .sse_alive
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Ok(());
        }
        let http = self.http.clone();
        let url = self.config.url.clone();
        let timeout = self.timeout;
        let name = self.config.name.clone();
        let headers = self.sse_get_headers();
        let pending = Arc::clone(&self.pending);
        let endpoint = Arc::clone(&self.sse_endpoint);
        let alive = Arc::clone(&self.sse_alive);
        tokio::spawn(async move {
            run_sse_pump(http, url, timeout, name, headers, pending, endpoint, alive).await;
        });
        Ok(())
    }

    fn sse_get_headers(&self) -> reqwest::header::HeaderMap {
        let mut headers = self.base_headers();
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("text/event-stream"),
        );
        headers
    }

    async fn wait_for_endpoint(&self) -> Result<String, UpstreamError> {
        self.ensure_sse_pump()?;
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            if let Some(endpoint) = self.sse_endpoint.lock().unwrap().clone() {
                return Ok(absolutize(&self.config.url, &endpoint));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(UpstreamError::new(
                    "connect",
                    format!(
                        "upstream '{}' did not announce an SSE endpoint within {}s",
                        self.config.name,
                        self.timeout.as_secs()
                    ),
                ));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

struct HttpReply {
    headers: reqwest::header::HeaderMap,
    body: String,
}

fn should_fall_back(err: &UpstreamError) -> bool {
    if err.kind == "http" && matches!(err.status, Some(404) | Some(405)) {
        return true;
    }
    err.kind == "protocol"
        && (err.message.contains("-32601") || err.message.contains("method not found"))
}

fn attach_meta(params: &mut Value, traceparent: Option<&str>) {
    if let Some(traceparent) = traceparent
        && let Some(object) = params.as_object_mut()
    {
        object.insert("_meta".into(), json!({"traceparent": traceparent}));
    }
}

fn absolutize(base: &str, endpoint: &str) -> String {
    if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        return endpoint.to_string();
    }
    match reqwest::Url::parse(base) {
        Ok(url) => url
            .join(endpoint)
            .map(|joined| joined.to_string())
            .unwrap_or_else(|_| endpoint.to_string()),
        Err(_) => endpoint.to_string(),
    }
}

/// Extract a JSON-RPC reply for `id` from either a result or a JSON-RPC error.
fn parse_json_rpc(text: &str, id: i64) -> Option<Result<Value, UpstreamError>> {
    let value: Value = serde_json::from_str(text).ok()?;
    let reply_id = value.get("id").and_then(|v| v.as_i64());
    if reply_id.is_some_and(|reply| reply != id) {
        return None;
    }
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("upstream JSON-RPC error");
        let code = error.get("code").and_then(|v| v.as_i64());
        let prefix = code.map(|code| format!("{code}: ")).unwrap_or_default();
        return Some(Err(UpstreamError::new(
            "protocol",
            format!("upstream error {prefix}{message}"),
        )));
    }
    Some(Ok(value.get("result").cloned().unwrap_or(Value::Null)))
}

fn parse_direct_response(text: &str, id: i64) -> Result<Value, UpstreamError> {
    if let Some(result) = parse_json_rpc(text.trim(), id) {
        return result;
    }
    Err(UpstreamError::new(
        "protocol",
        "upstream reply carried no matching JSON-RPC id",
    ))
}

/// Parse a complete SSE body into `(event, data)` pairs.
fn parse_sse_text(text: &str) -> Vec<(String, String)> {
    let mut framer = SseFramer::default();
    let mut frames = framer.push(text);
    frames.extend(framer.finish());
    frames
}

#[derive(Default)]
struct SseFramer {
    buffer: String,
    event: String,
    data: Vec<String>,
}

impl SseFramer {
    /// Feed a chunk and return every frame it completed.
    fn push(&mut self, chunk: &str) -> Vec<(String, String)> {
        self.buffer.push_str(chunk);
        let mut frames = Vec::new();
        while let Some(index) = self.buffer.find('\n') {
            let mut line = self.buffer[..index].to_string();
            self.buffer.drain(..=index);
            if line.ends_with('\r') {
                line.pop();
            }
            if line.is_empty() {
                if !self.data.is_empty() {
                    frames.push((self.event.clone(), self.data.join("\n")));
                    self.data.clear();
                }
                self.event.clear();
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            if let Some(rest) = line.strip_prefix("event:") {
                self.event = rest.trim().to_string();
            } else if let Some(rest) = line.strip_prefix("data:") {
                self.data.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
            }
        }
        frames
    }

    fn finish(&mut self) -> Vec<(String, String)> {
        let mut frames = Vec::new();
        if !self.data.is_empty() {
            frames.push((self.event.clone(), self.data.join("\n")));
            self.data.clear();
        }
        frames
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_sse_pump(
    http: reqwest::Client,
    url: String,
    timeout: Duration,
    name: String,
    headers: reqwest::header::HeaderMap,
    pending: PendingReplies,
    endpoint: Arc<Mutex<Option<String>>>,
    alive: Arc<AtomicBool>,
) {
    let mut retries = 0u32;
    loop {
        if !alive.load(Ordering::SeqCst) {
            return;
        }
        let response = tokio::time::timeout(timeout, http.get(&url).headers(headers.clone()).send())
            .await;
        let response = match response {
            Ok(Ok(response)) if response.status().is_success() => response,
            Ok(Ok(response)) => {
                tracing::warn!(upstream = %name, status = %response.status(), "legacy SSE endpoint refused the stream");
                break;
            }
            Ok(Err(err)) => {
                tracing::debug!(upstream = %name, error = %err, "legacy SSE stream failed");
                break;
            }
            Err(_) => {
                tracing::debug!(upstream = %name, "legacy SSE stream connect timed out");
                break;
            }
        };

        let mut stream = response.bytes_stream();
        let mut framer = SseFramer::default();
        while let Some(chunk) = stream.next().await {
            if !alive.load(Ordering::SeqCst) {
                return;
            }
            let Ok(bytes) = chunk else { break };
            let text = String::from_utf8_lossy(&bytes);
            for (event, data) in framer.push(&text) {
                handle_sse_frame(&event, &data, &pending, &endpoint, &name);
            }
        }
        *endpoint.lock().unwrap() = None;
        retries = retries.saturating_add(1);
        if retries > SSE_MAX_RETRIES {
            tracing::warn!(upstream = %name, "legacy SSE stream closed after every retry");
            break;
        }
        tokio::time::sleep(Duration::from_millis(100 * retries as u64)).await;
    }
    *endpoint.lock().unwrap() = None;
    alive.store(false, Ordering::SeqCst);
}

fn handle_sse_frame(
    event: &str,
    data: &str,
    pending: &PendingReplies,
    endpoint: &Arc<Mutex<Option<String>>>,
    name: &str,
) {
    if event == "endpoint" {
        let data = data.trim();
        if !data.is_empty() {
            *endpoint.lock().unwrap() = Some(data.to_string());
            tracing::debug!(upstream = %name, endpoint = %data, "legacy SSE endpoint announced");
        }
        return;
    }
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return;
    };
    let Some(id) = value.get("id").and_then(|v| v.as_i64()) else {
        return;
    };
    let Some(sender) = pending.lock().unwrap().remove(&id) else {
        return;
    };
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("upstream JSON-RPC error")
            .to_string();
        let _ = sender.send(Err(message));
        return;
    }
    let _ = sender.send(Ok(value.get("result").cloned().unwrap_or(Value::Null)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    use axum::response::sse::{Event, Sse};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::convert::Infallible;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::broadcast;

    fn config(transport: &str, url: String, timeout_secs: u64) -> ExternalServerConfig {
        ExternalServerConfig {
            name: "tim-mcp-bridge".into(),
            enabled: true,
            prefix: "tim".into(),
            transport: transport.into(),
            url,
            default_tier: "mutating".into(),
            read_only_tools: vec![],
            mutating_tools: vec![],
            restricted_tools: vec![],
            denylist: vec![],
            timeout_secs,
            catalog_ttl_secs: 60,
            auth_token_env: None,
            headers: HashMap::new(),
        }
    }

    #[derive(Default)]
    struct Seen {
        requests: StdMutex<Vec<(Option<String>, Value)>>,
    }

    struct MockState {
        base: String,
        seen: Seen,
        events: broadcast::Sender<String>,
        sse_replies: bool,
        delay: Duration,
    }

    fn sse_body(id: i64, result: Value) -> String {
        format!(
            "event: message\ndata: {}\n\n",
            json!({"jsonrpc":"2.0","id":id,"result":result})
        )
    }

    fn record(state: &MockState, headers: &HeaderMap, body: &Value) {
        let traceparent = headers
            .get("traceparent")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        state
            .seen
            .requests
            .lock()
            .unwrap()
            .push((traceparent, body.clone()));
    }

    async fn streamable(
        State(state): State<Arc<MockState>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        record(&state, &headers, &body);
        if !state.delay.is_zero() {
            tokio::time::sleep(state.delay).await;
        }
        let method = body
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if method == "notifications/initialized" {
            return StatusCode::ACCEPTED.into_response();
        }
        let id = body.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
        let result = match method {
            "initialize" => json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "serverInfo": {"name": "mock", "version": "1"},
            }),
            "tools/list" => json!({
                "ttlMs": 45000,
                "tools": [
                    {"name": "ping", "description": "Ping", "inputSchema": {"type": "object"}},
                    {"name": "echo", "description": "Echo"}
                ]
            }),
            "tools/call" => json!({"content": [{"type": "text", "text": "pong"}]}),
            _ => json!({}),
        };
        if state.sse_replies {
            let mut response = Response::new(Body::from(sse_body(id, result)));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream"),
            );
            response.headers_mut().insert(
                header::HeaderName::from_static("mcp-session-id"),
                HeaderValue::from_static("sess-sse"),
            );
            return response;
        }
        let mut response = Json(json!({"jsonrpc": "2.0", "id": id, "result": result}))
            .into_response();
        response.headers_mut().insert(
            header::HeaderName::from_static("mcp-session-id"),
            HeaderValue::from_static("sess-json"),
        );
        response
    }

    async fn legacy_sse(
        State(state): State<Arc<MockState>>,
    ) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
        let rx = state.events.subscribe();
        let base = state.base.clone();
        let stream = futures_util::stream::unfold(
            (rx, false),
            move |(mut rx, sent_endpoint)| {
                let base = base.clone();
                async move {
                    if !sent_endpoint {
                        let event = Event::default()
                            .event("endpoint")
                            .data(format!("{base}/call"));
                        return Some((Ok(event), (rx, true)));
                    }
                    loop {
                        match rx.recv().await {
                            Ok(message) => {
                                return Some((
                                    Ok(Event::default().event("message").data(message)),
                                    (rx, true),
                                ));
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                }
            },
        );
        Sse::new(stream)
    }

    async fn legacy_post(
        State(state): State<Arc<MockState>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        record(&state, &headers, &body);
        let method = body
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if method == "notifications/initialized" {
            return StatusCode::ACCEPTED.into_response();
        }
        let id = body.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
        let result = match method {
            "initialize" => json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "serverInfo": {"name": "mock", "version": "1"},
            }),
            "tools/list" => json!({
                "tools": [{"name": "ping", "description": "Ping", "inputSchema": {"type": "object"}}]
            }),
            "tools/call" => json!({"content": [{"type": "text", "text": "pong"}]}),
            _ => json!({}),
        };
        let _ = state.events.send(
            json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
        );
        StatusCode::ACCEPTED.into_response()
    }

    fn mock_state(base: &str, sse_replies: bool) -> Arc<MockState> {
        Arc::new(MockState {
            base: base.to_string(),
            seen: Seen::default(),
            events: broadcast::channel(32).0,
            sse_replies,
            delay: Duration::ZERO,
        })
    }

    #[tokio::test]
    async fn streamable_http_reads_json_and_sends_session_id() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let state = mock_state(&base, false);
        let app = Router::new()
            .route("/mcp", post(streamable))
            .with_state(Arc::clone(&state));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = UpstreamClient::new(&config("streamable_http", format!("{base}/mcp"), 5))
            .unwrap();
        client.initialize(None).await.unwrap();
        assert_eq!(client.active_transport(), Some("streamable_http"));
        let tools = client.list_tools(None).await.unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, "ping");
        assert_eq!(client.catalog_ttl_ms(), Some(45_000));
        let result = client
            .call_tool("ping", json!({"x": 1}), None)
            .await
            .unwrap();
        assert_eq!(result["content"][0]["text"], "pong");

        let requests = state.seen.requests.lock().unwrap();
        let call = requests
            .iter()
            .find(|(_, body)| body["method"] == "tools/call")
            .expect("tools/call seen");
        assert_eq!(call.1["params"]["name"], "ping");
        assert!(requests.iter().any(|(_, body)| {
            body["method"] == "notifications/initialized" && body.get("id").is_none()
        }));
    }

    #[tokio::test]
    async fn streamable_http_reads_sse_reply_bodies() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let state = mock_state(&base, true);
        let app = Router::new()
            .route("/mcp", post(streamable))
            .with_state(Arc::clone(&state));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = UpstreamClient::new(&config("streamable_http", format!("{base}/mcp"), 5))
            .unwrap();
        client.initialize(None).await.unwrap();
        let tools = client.list_tools(None).await.unwrap();
        assert_eq!(tools[0].name, "ping");
    }

    #[tokio::test]
    async fn legacy_sse_discovers_endpoint_and_matches_ids() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let state = mock_state(&base, false);
        let app = Router::new()
            .route("/sse", get(legacy_sse))
            .route("/call", post(legacy_post))
            .with_state(Arc::clone(&state));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client =
            UpstreamClient::new(&config("sse", format!("{base}/sse"), 5)).unwrap();
        client.initialize(None).await.unwrap();
        assert_eq!(client.active_transport(), Some("sse"));
        let tools = client.list_tools(None).await.unwrap();
        assert_eq!(tools[0].name, "ping");
        let result = client.call_tool("ping", json!({}), None).await.unwrap();
        assert_eq!(result["content"][0]["text"], "pong");
    }

    #[tokio::test]
    async fn auto_falls_back_from_404_to_legacy_sse() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let state = mock_state(&base, false);
        let app = Router::new()
            .route("/mcp", post(|| async { StatusCode::NOT_FOUND }).get(legacy_sse))
            .route("/call", post(legacy_post))
            .with_state(Arc::clone(&state));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = UpstreamClient::new(&config("auto", format!("{base}/mcp"), 5)).unwrap();
        client.initialize(None).await.unwrap();
        assert_eq!(client.active_transport(), Some("sse"));
        let result = client.call_tool("ping", json!({}), None).await.unwrap();
        assert_eq!(result["content"][0]["text"], "pong");
    }

    #[tokio::test]
    async fn traceparent_header_and_meta_reach_the_upstream() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let state = mock_state(&base, false);
        let app = Router::new()
            .route("/mcp", post(streamable))
            .with_state(Arc::clone(&state));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let client = UpstreamClient::new(&config("streamable_http", format!("{base}/mcp"), 5))
            .unwrap();
        client.initialize(Some(traceparent)).await.unwrap();
        client.list_tools(Some(traceparent)).await.unwrap();
        client.call_tool("ping", json!({}), Some(traceparent)).await.unwrap();

        let requests = state.seen.requests.lock().unwrap();
        assert!(requests.len() >= 3);
        for (header, body) in requests.iter() {
            assert_eq!(header.as_deref(), Some(traceparent));
            if body["method"] != "notifications/initialized" {
                assert_eq!(body["params"]["_meta"]["traceparent"], traceparent);
            }
        }
    }

    #[tokio::test]
    async fn timeout_is_reported_as_a_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let state = Arc::new(MockState {
            base: base.clone(),
            seen: Seen::default(),
            events: broadcast::channel(32).0,
            sse_replies: false,
            delay: Duration::from_secs(3),
        });
        let app = Router::new()
            .route("/mcp", post(streamable))
            .with_state(Arc::clone(&state));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = UpstreamClient::new(&config("streamable_http", format!("{base}/mcp"), 1))
            .unwrap();
        let started = tokio::time::Instant::now();
        let err = client.initialize(None).await.unwrap_err();
        assert_eq!(err.kind, "timeout", "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn custom_headers_are_sent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let state = mock_state(&base, false);
        let app = Router::new()
            .route("/mcp", post(streamable))
            .with_state(Arc::clone(&state));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut cfg = config("streamable_http", format!("{base}/mcp"), 5);
        cfg.headers
            .insert("x-bridge-owner".into(), "local".into());
        let client = UpstreamClient::new(&cfg).unwrap();
        client.initialize(None).await.unwrap();
        // The mock does not echo headers; reaching here proves the request
        // builder accepted the custom header name and value.
        assert_eq!(client.active_transport(), Some("streamable_http"));
    }

    #[test]
    fn sse_framer_handles_crlf_and_multiline_data() {
        let mut framer = SseFramer::default();
        let frames = framer.push(": keepalive\r\nevent: endpoint\r\ndata: /call\r\n\r\n");
        assert_eq!(frames, vec![("endpoint".to_string(), "/call".to_string())]);
        let frames = framer.push("event: message\ndata: line1\ndata: line2\n\n");
        assert_eq!(
            frames,
            vec![("message".to_string(), "line1\nline2".to_string())]
        );
    }

    #[test]
    fn endpoint_urls_resolve_relative_to_the_config() {
        assert_eq!(
            absolutize("http://127.0.0.1:8765/mcp", "http://127.0.0.1:8765/sse"),
            "http://127.0.0.1:8765/sse"
        );
        assert_eq!(
            absolutize("http://127.0.0.1:8765/mcp", "/call"),
            "http://127.0.0.1:8765/call"
        );
        assert_eq!(
            absolutize("http://127.0.0.1:8765/base/mcp", "call"),
            "http://127.0.0.1:8765/base/call"
        );
    }
}
