//! MCP catalog plus a client that actually calls a server.
//!
//! The catalog (`McpRegistry`) records configured servers. Stdio servers speak
//! Content-Length framed JSON-RPC. HTTP servers speak JSON-RPC over POST.
//! Discovered tools are registered with the tool service under `mcp_<server>_<tool>`.

pub mod catalog;
pub mod distributed;
pub mod lockdown;
pub mod tasks;
pub mod upstreams;

use crate::mcp::lockdown::{LockdownRejection, McpLockdown};
use crate::tools::registry::ToolSafety;
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

/// Protocol revision this client advertises on every Streamable HTTP request.
/// Older peers keep working: the daemon falls back to body parsing when the
/// `Mcp-*` headers are absent.
pub const MCP_PROTOCOL_VERSION: &str = "2026-07-28";

/// Routing metadata carried by the streamable HTTP transport headers.
///
/// Reading these before the body lets the daemon enforce the read-only
/// lockdown and route a call without allocating or deserializing JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpHeaderRouting {
    /// `Mcp-Method`, e.g. `tools/call`.
    pub method: Option<String>,
    /// `Mcp-Name`, the tool name for `tools/call`.
    pub name: Option<String>,
    /// `Mcp-Protocol-Version` when the peer sent one.
    pub protocol_version: Option<String>,
}

impl McpHeaderRouting {
    /// True when the headers say this request executes a tool.
    pub fn is_tool_call(&self) -> bool {
        self.method
            .as_deref()
            .is_some_and(|method| method.eq_ignore_ascii_case("tools/call"))
    }
}

/// Parse the `Mcp-*` request headers. Absent or blank values stay `None` so a
/// header-less request falls back to body parsing.
fn header_value(headers: &HeaderMap, name: &'static str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub fn header_routing(headers: &HeaderMap) -> McpHeaderRouting {
    McpHeaderRouting {
        method: header_value(headers, "mcp-method"),
        name: header_value(headers, "mcp-name"),
        protocol_version: header_value(headers, "mcp-protocol-version"),
    }
}

/// Enforce the read-only lockdown from the transport headers, before the
/// JSON-RPC body is read.
///
/// Only `tools/call` can change state, so every other method passes. A
/// `tools/call` that does not name its tool is refused: the tier cannot be
/// proven read-only, so the switch fails closed.
///
/// `None` means either the switch is off or the request carries no routing
/// headers; the body-parsing path then decides.
pub fn locked_by_headers(switch: &McpLockdown, headers: &HeaderMap) -> Option<LockdownRejection> {
    if !switch.is_engaged() {
        return None;
    }
    let routing = header_routing(headers);
    if !routing.is_tool_call() {
        return None;
    }
    let name = routing.name.as_deref().unwrap_or_default().trim();
    let tier = if name.is_empty() {
        crate::mcp::distributed::PermissionTier::Restricted
    } else {
        crate::mcp::distributed::infer_permission_tier(name, ToolSafety::ReadOnly, None)
    };
    if !crate::mcp::lockdown::blocks(tier) {
        return None;
    }
    let label = if name.is_empty() { "(unnamed tool)" } else { name };
    Some(crate::mcp::lockdown::rejection(label, tier))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct McpServer {
    pub name: String,
    pub url: String,
    pub healthy: bool,
}

pub struct McpRegistry {
    servers: Mutex<Vec<McpServer>>,
}

impl McpRegistry {
    pub fn new() -> Self {
        Self {
            servers: Mutex::new(vec![]),
        }
    }
    pub fn register(&self, server: McpServer) {
        self.servers.lock().unwrap().push(server);
    }
    pub fn list(&self) -> Vec<McpServer> {
        self.servers.lock().unwrap().clone()
    }
    pub fn set_health(&self, name: &str, healthy: bool) {
        for server in self.servers.lock().unwrap().iter_mut() {
            if server.name == name {
                server.healthy = healthy;
            }
        }
    }
}

impl Default for McpRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug)]
pub struct McpLaunch {
    pub name: String,
    pub transport: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub url: Option<String>,
    pub env: HashMap<String, String>,
}

pub struct McpHost {
    pub registry: Arc<McpRegistry>,
    sessions: Mutex<HashMap<String, Arc<dyn McpSession>>>,
}

impl McpHost {
    pub fn new() -> Self {
        Self {
            registry: Arc::new(McpRegistry::new()),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub async fn connect(&self, launch: &McpLaunch) -> Result<Vec<Value>, String> {
        let session: Arc<dyn McpSession> = if launch.transport == "http" {
            let url = launch
                .url
                .clone()
                .ok_or_else(|| "http MCP server needs a url".to_string())?;
            Arc::new(HttpSession::connect(&url).await?)
        } else {
            let command = launch
                .command
                .clone()
                .ok_or_else(|| "stdio MCP server needs a command".to_string())?;
            // The reader thread is the first to see the pipe close, so it is
            // what marks the server unhealthy in the catalog.
            let registry = Arc::clone(&self.registry);
            let name = launch.name.clone();
            Arc::new(StdioSession::spawn(
                &command,
                &launch.args,
                &launch.env,
                move || {
                    registry.set_health(&name, false);
                },
            )?)
        };
        let label = launch
            .url
            .clone()
            .or_else(|| launch.command.clone())
            .unwrap_or_default();
        self.registry.register(McpServer {
            name: launch.name.clone(),
            url: label,
            healthy: false,
        });
        session.initialize().await?;
        let tools = session.list_tools().await?;
        self.registry.set_health(&launch.name, true);
        self.sessions
            .lock()
            .unwrap()
            .insert(launch.name.clone(), session);
        Ok(tools)
    }

    pub async fn call(&self, server: &str, tool: &str, arguments: Value) -> Result<String, String> {
        self.call_with_timeout(server, tool, arguments, Duration::from_secs(30))
            .await
    }

    pub async fn call_with_timeout(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<String, String> {
        let session = self
            .sessions
            .lock()
            .unwrap()
            .get(server)
            .cloned()
            .ok_or_else(|| format!("MCP server `{server}` is not connected"))?;
        session
            .call_tool_with_timeout(tool, arguments, timeout)
            .await
    }
}

impl Default for McpHost {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
trait McpSession: Send + Sync {
    async fn initialize(&self) -> Result<(), String>;
    async fn list_tools(&self) -> Result<Vec<Value>, String>;
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<String, String>;
    async fn call_tool_with_timeout(
        &self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<String, String> {
        tokio::time::timeout(timeout, self.call_tool(name, arguments))
            .await
            .map_err(|_| format!("MCP request timed out after {}s", timeout.as_secs()))?
    }
}

struct StdioSession {
    stdin: Mutex<ChildStdin>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    next: AtomicI64,
    child: Mutex<Option<Child>>,
    /// Set once the server's stdout closes. A later call fails at once
    /// instead of waiting out the request timeout.
    closed: Arc<AtomicBool>,
}

impl StdioSession {
    fn spawn(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
        on_close: impl FnOnce() + Send + 'static,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // A new process group so dropping the session can signal the server and
        // anything it spawned, not only the direct child.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to start MCP server: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "MCP server stdin missing".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "MCP server stdout missing".to_string())?;
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let pending_reader = Arc::clone(&pending);
        let closed_reader = Arc::clone(&closed);
        std::thread::spawn(move || read_stdio(stdout, pending_reader, closed_reader, on_close));
        Ok(Self {
            stdin: Mutex::new(stdin),
            pending,
            next: AtomicI64::new(1),
            child: Mutex::new(Some(child)),
            closed,
        })
    }

    async fn rpc(&self, method: &str, params: Value, notify: bool) -> Result<Value, String> {
        self.rpc_with_timeout(method, params, notify, Duration::from_secs(30))
            .await
    }

    async fn rpc_with_timeout(
        &self,
        method: &str,
        params: Value,
        notify: bool,
        timeout: Duration,
    ) -> Result<Value, String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("MCP server closed its output".into());
        }
        if notify {
            let body = json!({"jsonrpc":"2.0","method": method, "params": params});
            write_stdin(&self.stdin, &body)?;
            return Ok(Value::Null);
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let body = json!({"jsonrpc":"2.0","id": id, "method": method, "params": params});
        if let Err(error) = write_stdin(&self.stdin, &body) {
            self.pending.lock().unwrap().remove(&id);
            return Err(error);
        }
        let message = take_reply(&self.pending, id, rx, timeout).await?;
        if let Some(error) = message.get("error") {
            return Err(error.to_string());
        }
        Ok(message.get("result").cloned().unwrap_or(Value::Null))
    }
}

impl Drop for StdioSession {
    fn drop(&mut self) {
        let child = self.child.lock().unwrap().take();
        if let Some(child) = child {
            // Reaping stays off the caller. An async worker must not block in wait.
            std::thread::spawn(move || reap_mcp_child(child));
        }
    }
}

async fn take_reply(
    pending: &Mutex<HashMap<i64, oneshot::Sender<Value>>>,
    id: i64,
    rx: oneshot::Receiver<Value>,
    wait: Duration,
) -> Result<Value, String> {
    match tokio::time::timeout(wait, rx).await {
        Ok(Ok(message)) => Ok(message),
        Ok(Err(_)) => {
            pending.lock().unwrap().remove(&id);
            Err("MCP server closed the response".into())
        }
        Err(_) => {
            pending.lock().unwrap().remove(&id);
            Err("MCP request timed out".into())
        }
    }
}

fn reap_mcp_child(mut child: Child) {
    let pid = child.id();
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(pid) {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

#[async_trait::async_trait]
impl McpSession for StdioSession {
    async fn initialize(&self) -> Result<(), String> {
        self.rpc("initialize", init_params(), false).await?;
        self.rpc("notifications/initialized", json!({}), true)
            .await?;
        Ok(())
    }
    async fn list_tools(&self) -> Result<Vec<Value>, String> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..10 {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let value = self.rpc("tools/list", params, false).await?;
            if let Some(batch) = value.get("tools").and_then(|v| v.as_array()) {
                tools.extend(batch.clone());
            }
            cursor = value
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<String, String> {
        self.call_tool_with_timeout(name, arguments, Duration::from_secs(30))
            .await
    }
    async fn call_tool_with_timeout(
        &self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<String, String> {
        let result = self
            .rpc_with_timeout(
                "tools/call",
                json!({"name": name, "arguments": arguments}),
                false,
                timeout,
            )
            .await?;
        render_tool_result(&result)
    }
}

struct HttpSession {
    client: reqwest::Client,
    url: String,
    session: Mutex<Option<String>>,
    next: AtomicI64,
}

impl HttpSession {
    async fn connect(url: &str) -> Result<Self, String> {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("MCP url must be http or https".into());
        }
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(|e| e.to_string())?,
            url: url.to_string(),
            session: Mutex::new(None),
            next: AtomicI64::new(1),
        })
    }

    async fn rpc(&self, method: &str, params: Value, notify: bool) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let body = if notify {
            json!({"jsonrpc":"2.0","method": method, "params": params})
        } else {
            json!({"jsonrpc":"2.0","id": id, "method": method, "params": params})
        };
        let mut request = self
            .client
            .post(&self.url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", MCP_PROTOCOL_VERSION)
            .header("mcp-method", method);
        // `Mcp-Name` is what a server-side lockdown reads before the body.
        if method.eq_ignore_ascii_case("tools/call")
            && let Some(name) = params.get("name").and_then(|value| value.as_str())
        {
            request = request.header("mcp-name", name);
        }
        let mut request = request.json(&body);
        if let Some(session) = self.session.lock().unwrap().clone() {
            request = request.header("mcp-session-id", session);
        }
        let response = request
            .send()
            .await
            .map_err(|e| format!("MCP HTTP failed: {e}"))?;
        if let Some(session) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.session.lock().unwrap() = Some(session.to_string());
        }
        let status = response.status();
        if notify && (status.is_success() || status.as_u16() == 202) {
            return Ok(Value::Null);
        }
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("MCP HTTP {}: {}", status.as_u16(), clip(&text)));
        }
        let value = parse_http_payload(&text)?;
        if let Some(error) = value.get("error") {
            return Err(error.to_string());
        }
        Ok(value.get("result").cloned().unwrap_or(value))
    }
}

#[async_trait::async_trait]
impl McpSession for HttpSession {
    async fn initialize(&self) -> Result<(), String> {
        self.rpc("initialize", init_params(), false).await?;
        self.rpc("notifications/initialized", json!({}), true)
            .await?;
        Ok(())
    }
    async fn list_tools(&self) -> Result<Vec<Value>, String> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..10 {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let value = self.rpc("tools/list", params, false).await?;
            if let Some(batch) = value.get("tools").and_then(|v| v.as_array()) {
                tools.extend(batch.clone());
            }
            cursor = value
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<String, String> {
        let result = self
            .rpc(
                "tools/call",
                json!({"name": name, "arguments": arguments}),
                false,
            )
            .await?;
        render_tool_result(&result)
    }
    async fn call_tool_with_timeout(
        &self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<String, String> {
        tokio::time::timeout(timeout, self.call_tool(name, arguments))
            .await
            .map_err(|_| format!("MCP request timed out after {}s", timeout.as_secs()))?
    }
}

fn init_params() -> Value {
    json!({
        "protocolVersion": MCP_PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": {"name": "temu-borg", "version": "0.1.0"}
    })
}

fn render_tool_result(result: &Value) -> Result<String, String> {
    let failed = result
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let text = result
        .get("content")
        .and_then(|v| v.as_array())
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| part.get("text").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| result.to_string());
    if failed { Err(text) } else { Ok(text) }
}

fn parse_http_payload(text: &str) -> Result<Value, String> {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return Ok(value);
    }
    for line in text.lines() {
        let Some(data) = line.trim().strip_prefix("data:") else {
            continue;
        };
        if let Ok(value) = serde_json::from_str::<Value>(data.trim()) {
            return Ok(value);
        }
    }
    Err("MCP response was not JSON".into())
}

fn write_stdin(stdin: &Mutex<ChildStdin>, value: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    let mut stdin = stdin.lock().unwrap();
    write!(stdin, "Content-Length: {}\r\n\r\n", bytes.len()).map_err(|e| e.to_string())?;
    stdin.write_all(&bytes).map_err(|e| e.to_string())?;
    stdin.flush().map_err(|e| e.to_string())
}

fn read_stdio(
    stdout: impl Read + Send,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    closed: Arc<AtomicBool>,
    on_close: impl FnOnce(),
) {
    let mut reader = BufReader::new(stdout);
    while let Some(value) = read_frame(&mut reader) {
        let Some(id) = value.get("id").and_then(|v| v.as_i64()) else {
            continue;
        };
        if let Some(tx) = pending.lock().unwrap().remove(&id) {
            let _ = tx.send(value);
        }
    }
    // The server exited or its pipe broke. Every caller waiting on a reply
    // is released now rather than after the request timeout, and the session
    // is marked so later calls fail immediately.
    closed.store(true, Ordering::SeqCst);
    on_close();
    let stuck: Vec<_> = pending.lock().unwrap().drain().collect();
    for (_, tx) in stuck {
        // An error object, so the caller sees a failure and not an empty result.
        let _ = tx.send(json!({"error": {"code": -32000, "message": "MCP server closed its output before replying"}}));
    }
}

const MAX_MCP_HEADER_LINE: usize = 8 * 1024;
const MAX_MCP_FRAME: usize = 8 * 1024 * 1024;

fn read_frame(reader: &mut BufReader<impl Read>) -> Option<Value> {
    let mut content_length = None;
    loop {
        let line = read_header_line(reader)?;
        if line.is_empty() {
            return None;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse::<usize>().ok();
        }
    }
    let length = content_length?;
    if length > MAX_MCP_FRAME {
        return None;
    }
    let mut buf = vec![0u8; length];
    reader.read_exact(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

/// Reads one header line, including its trailing newline, and refuses a line
/// that grows past the cap before the newline arrives.
fn read_header_line(reader: &mut BufReader<impl Read>) -> Option<String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = reader.read(&mut byte).ok()?;
        if n == 0 {
            return if line.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&line).into_owned())
            };
        }
        line.push(byte[0]);
        if line.len() > MAX_MCP_HEADER_LINE {
            return None;
        }
        if byte[0] == b'\n' {
            return Some(String::from_utf8_lossy(&line).into_owned());
        }
    }
}

fn clip(text: &str) -> String {
    let mut end = text.len().min(400);
    while !text.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    text[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn a_timed_out_mcp_call_drops_its_pending_reply() {
        let pending = Mutex::new(HashMap::new());
        let (tx, rx) = oneshot::channel();
        pending.lock().unwrap().insert(7, tx);
        let error = take_reply(&pending, 7, rx, Duration::from_millis(30))
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(pending.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn dropping_a_session_kills_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("child.pid");
        let code = format!(
            "import os,time\npid=os.fork()\nif pid==0:\n    time.sleep(60)\nelse:\n    open({path:?},'w').write(str(pid))\n    time.sleep(60)\n",
            path = pid_path
        );
        let session =
            StdioSession::spawn("python3", &["-c".into(), code], &HashMap::new(), || {}).unwrap();
        let started = std::time::Instant::now();
        let grandchild = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_path)
                && let Ok(pid) = text.trim().parse::<u32>()
                && pid != 0
            {
                break pid;
            }
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "child pid was not written"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        drop(session);
        let started = std::time::Instant::now();
        while process_alive(grandchild) {
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "grandchild {grandchild} still alive"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    fn process_alive(pid: u32) -> bool {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    #[test]
    fn an_oversized_content_length_is_rejected_before_allocation() {
        let header = format!("Content-Length: {}\r\n\r\n", u64::MAX);
        let mut reader = BufReader::new(std::io::Cursor::new(header.into_bytes()));
        assert!(read_frame(&mut reader).is_none());
    }

    #[test]
    fn a_header_line_past_the_cap_is_not_buffered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("header.bin");
        std::fs::write(&path, vec![b'a'; 2 * 1024 * 1024]).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let before = process_rchar();
        let mut reader = BufReader::new(file);
        assert!(read_frame(&mut reader).is_none());
        let after = process_rchar();
        assert!(
            after.saturating_sub(before) < 1_048_576,
            "buffered {} header bytes",
            after.saturating_sub(before)
        );
    }

    #[test]
    fn a_small_frame_still_parses() {
        let body = br#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
        let mut bytes = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        bytes.extend_from_slice(body);
        let mut reader = BufReader::new(std::io::Cursor::new(bytes));
        let value = read_frame(&mut reader).unwrap();
        assert_eq!(value["id"], 1);
    }

    fn process_rchar() -> u64 {
        let text = std::fs::read_to_string("/proc/self/io").unwrap_or_default();
        text.lines()
            .find_map(|line| line.strip_prefix("rchar:"))
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(0)
    }

    #[test]
    fn header_routing_reads_the_transport_headers_in_any_case() {
        let mut headers = HeaderMap::new();
        headers.insert("Mcp-Method", "tools/call".parse().unwrap());
        headers.insert("mcp-name", "  read_file  ".parse().unwrap());
        headers.insert("MCP-PROTOCOL-VERSION", MCP_PROTOCOL_VERSION.parse().unwrap());
        let routing = header_routing(&headers);
        assert_eq!(routing.method.as_deref(), Some("tools/call"));
        assert_eq!(routing.name.as_deref(), Some("read_file"));
        assert_eq!(routing.protocol_version.as_deref(), Some(MCP_PROTOCOL_VERSION));
        assert!(routing.is_tool_call());

        // A blank header is the same as a missing one.
        let mut blank = HeaderMap::new();
        blank.insert("mcp-name", "   ".parse().unwrap());
        assert_eq!(header_routing(&blank), McpHeaderRouting::default());
        assert!(!header_routing(&blank).is_tool_call());
    }

    #[test]
    fn header_lockdown_blocks_a_mutating_tool_and_allows_a_read_only_one() {
        let mut headers = HeaderMap::new();
        headers.insert("mcp-method", "tools/call".parse().unwrap());
        headers.insert("mcp-name", "write_file".parse().unwrap());
        let switch = McpLockdown::new();

        // The switch is off, so nothing is refused.
        assert!(locked_by_headers(&switch, &headers).is_none());

        switch.set(true);
        let rejection = locked_by_headers(&switch, &headers).expect("mutating tool is blocked");
        assert_eq!(rejection.exit_code, 423);
        assert!(rejection.message.contains("write_file"), "{rejection:?}");
        assert!(rejection.message.contains("mutating"), "{rejection:?}");

        // A read-only tool keeps running under the switch.
        headers.insert("mcp-name", "read_file".parse().unwrap());
        assert!(locked_by_headers(&switch, &headers).is_none());

        // Listing tools is not an execution.
        headers.insert("mcp-method", "tools/list".parse().unwrap());
        headers.insert("mcp-name", "write_file".parse().unwrap());
        assert!(locked_by_headers(&switch, &headers).is_none());

        // No routing headers: the body path decides, not this check.
        assert!(locked_by_headers(&switch, &HeaderMap::new()).is_none());
    }

    #[test]
    fn a_tools_call_without_a_name_fails_closed_under_lockdown() {
        let mut headers = HeaderMap::new();
        headers.insert("mcp-method", "tools/call".parse().unwrap());
        let switch = McpLockdown::new();
        switch.set(true);
        let rejection = locked_by_headers(&switch, &headers).expect("unnamed call is refused");
        assert_eq!(rejection.exit_code, 423);
        assert!(rejection.message.contains("(unnamed tool)"), "{rejection:?}");
    }

    #[tokio::test]
    async fn stdio_server_is_listed_and_called() {
        let script =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_echo.py");
        let host = McpHost::new();
        let tools = host
            .connect(&McpLaunch {
                name: "echo".into(),
                transport: "stdio".into(),
                command: Some("python3".into()),
                args: vec![script.display().to_string()],
                url: None,
                env: HashMap::new(),
            })
            .await
            .unwrap();
        assert_eq!(tools[0]["name"], "echo");
        assert!(host.registry.list()[0].healthy);
        let text = host
            .call("echo", "echo", json!({"text": "pong"}))
            .await
            .unwrap();
        assert_eq!(text, "echo:pong");
    }

    /// A server that answers one call and then exits. The next call must fail
    /// quickly with a clear error, not wait out the request timeout.
    #[tokio::test]
    async fn a_dead_stdio_server_fails_fast_instead_of_hanging() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/mcp_die_after_first.py");
        let host = McpHost::new();
        host.connect(&McpLaunch {
            name: "dying".into(),
            transport: "stdio".into(),
            command: Some("python3".into()),
            args: vec![script.display().to_string()],
            url: None,
            env: HashMap::new(),
        })
        .await
        .unwrap();
        assert_eq!(
            host.call("dying", "once", json!({})).await.unwrap(),
            "first and only"
        );
        let started = std::time::Instant::now();
        let error = host.call("dying", "once", json!({})).await.unwrap_err();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "took {:?}",
            started.elapsed()
        );
        assert!(
            error.contains("closed")
                || error.contains("replying")
                || error.contains("response")
                || error.contains("Broken pipe"),
            "{error}"
        );
        // The reader thread marks the catalog. A write that fails in the same
        // instant can return before that thread runs, so wait briefly for it.
        let marked = std::time::Instant::now();
        while host.registry.list().iter().any(|server| server.healthy)
            && marked.elapsed() < std::time::Duration::from_secs(2)
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!host.registry.list().iter().any(|server| server.healthy));
    }
}
