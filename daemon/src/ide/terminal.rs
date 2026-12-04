//! Integrated terminal: pseudo-terminal sessions over WebSocket.
//!
//! Each WebSocket connection spawns one shell session inside a real PTY, so
//! interactive shells, line editing, and output streaming work as they would
//! in a local terminal. Sessions are gated by the admin key and restricted to
//! loopback unless `ide.allow_remote` is enabled. The shell uses the same
//! confinement as tool commands: bubblewrap when it is installed, and the host
//! only when `tools.allow_host_shell` is set. The daemon environment is not
//! passed through.

#[cfg(unix)]
use axum::extract::ws::{Message, WebSocketUpgrade};
#[cfg(unix)]
use axum::extract::{Query, State};
#[cfg(unix)]
use axum::http::{header, HeaderMap, StatusCode};
#[cfg(unix)]
use axum::response::Response;
#[cfg(unix)]
use futures_util::{SinkExt, StreamExt};
#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::future::Future;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;
#[cfg(unix)]
use tokio::sync::mpsc;

#[cfg(unix)]
use crate::data::gateway::{api_error, GatewayState};
#[cfg(unix)]
use crate::data::orchestrate::{is_loopback_origin, origin_allowed};
#[cfg(unix)]
use crate::tools::sandbox::{self, SandboxPolicy};

#[cfg(not(unix))]
use axum::http::StatusCode;
#[cfg(not(unix))]
use axum::response::Response;
#[cfg(not(unix))]
use crate::data::gateway::{api_error, GatewayState};

pub fn router() -> axum::Router<GatewayState> {
    axum::Router::new().route("/api/terminal", axum::routing::get(terminal_ws))
}

#[cfg(not(unix))]
async fn terminal_ws() -> Response {
    api_error(
        StatusCode::NOT_IMPLEMENTED,
        "integrated PTY terminal is only supported on Unix",
    )
}

#[cfg(unix)]
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(tag = "type")]
enum ClientMessage {
    #[serde(rename = "input")]
    Input { text: String },
    #[serde(rename = "resize")]
    Resize { cols: u16, rows: u16 },
    #[serde(rename = "kill")]
    Kill,
}

#[cfg(unix)]
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "type")]
enum ServerMessage {
    #[serde(rename = "output")]
    Output { text: String },
    #[serde(rename = "exit")]
    Exit { code: Option<i32> },
    #[serde(rename = "error")]
    Error { message: String },
}

#[cfg(unix)]
async fn terminal_ws(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<GatewayState>,
    _query: Query<HashMap<String, String>>,
) -> Response {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    let host = headers.get(header::HOST).and_then(|value| value.to_str().ok());
    if !state.ide_allow_remote {
        if !is_loopback_origin(origin) {
            return api_error(StatusCode::FORBIDDEN, "terminal origin must be loopback");
        }
    } else if !origin_allowed(origin, host) {
        return api_error(StatusCode::FORBIDDEN, "websocket origin is not local");
    }
    let auth = Arc::clone(&state.auth);
    let mut policy = state.tools.sandbox_policy();
    policy.root = state.ide_workspace.clone();
    ws.on_upgrade(move |socket| async move {
        let mut socket = socket;
        if auth.enabled {
            let key = match recv_within(ADMIN_KEY_WAIT, socket.recv()).await {
                Some(Ok(Message::Text(text))) => parse_admin_key(&text),
                _ => {
                    let _ = socket.close().await;
                    return;
                }
            };
            match key {
                Some(key) if auth.check_admin_key(Some(key.as_str())) => {}
                _ => {
                    let _ = socket.send(Message::Text(utf8(json_error("invalid or missing admin key")))).await;
                    let _ = socket.close().await;
                    return;
                }
            }
        }

        let (mut sink, mut stream) = socket.split();

        let (master, mut child) = match spawn_session(&policy) {
            Ok(session) => session,
            Err(e) => {
                let _ = sink.send(Message::Text(utf8(format!("failed to start terminal: {e}")))).await;
                let _ = sink.close().await;
                return;
            }
        };
        // The shell called setsid, so this pid is the process group to signal.
        let session_pid = child.id();

        let exit_code: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));
        let exit_watcher = exit_code.clone();
        let waiter = std::thread::spawn(move || {
            if let Ok(status) = child.wait() {
                *exit_watcher.lock().unwrap() = status.code();
            }
        });

        let master_fd = master.as_raw_fd();
        let (reader_file, writer_file) = match (dup_fd(master_fd), dup_fd(master_fd)) {
            (Ok(r), Ok(w)) => unsafe {
                (
                    std::fs::File::from_raw_fd(r),
                    std::fs::File::from_raw_fd(w),
                )
            },
            _ => {
                // The reader never starts, so nothing else will close the slave.
                end_session(session_pid);
                let _ = waiter.join();
                drop(master);
                let _ = sink
                    .send(Message::Text(utf8(json_error("failed to allocate terminal descriptors"))))
                    .await;
                let _ = sink.close().await;
                return;
            }
        };

        let (input_tx, mut input_rx) = mpsc::channel::<Vec<u8>>(64);
        let (output_tx, mut output_rx) = mpsc::channel::<Vec<u8>>(256);

        let writer = std::thread::spawn(move || {
            let mut file = writer_file;
            let mut blocked = false;
            while let Some(bytes) = input_rx.blocking_recv() {
                let mut remaining = &bytes[..];
                while !remaining.is_empty() {
                    match file.write(remaining) {
                        Ok(0) => break,
                        Ok(n) => remaining = &remaining[n..],
                        Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            if !blocked {
                                blocked = true;
                                std::thread::park_timeout(Duration::from_millis(10));
                            }
                            continue;
                        }
                        Err(_) => return,
                    }
                    blocked = false;
                }
            }
        });

        let reader = std::thread::spawn(move || {
            let mut file = reader_file;
            let mut buf = [0u8; 4096];
            let tx = output_tx;
            loop {
                match file.read(&mut buf) {
                    Ok(0) => {
                        let _ = tx.blocking_send(Vec::new());
                        return;
                    }
                    Ok(n) => {
                        if tx.blocking_send(buf[..n].to_vec()).is_err() {
                            return;
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        let _ = tx.blocking_send(Vec::new());
                        return;
                    }
                }
            }
        });

        let send_task = async move {
            while let Some(bytes) = output_rx.recv().await {
                if bytes.is_empty() {
                    let code = *exit_code.lock().unwrap();
                    let _ = sink
                        .send(Message::Text(utf8(
                            serde_json::to_string(&ServerMessage::Exit { code }).unwrap(),
                        )))
                        .await;
                    break;
                }
                let text = String::from_utf8_lossy(&bytes).to_string();
                let _ = sink
                    .send(Message::Text(utf8(
                        serde_json::to_string(&ServerMessage::Output { text }).unwrap(),
                    )))
                    .await;
            }
            let _ = sink.close().await;
        };

        let recv_input = input_tx.clone();
        let recv_task = async move {
            while let Some(Ok(msg)) = stream.next().await {
                match msg {
                    Message::Text(text) => {
                        if let Ok(client) = serde_json::from_str::<ClientMessage>(&text) {
                            match client {
                                ClientMessage::Input { text } => {
                                    if recv_input.send(text.into_bytes()).await.is_err() {
                                        break;
                                    }
                                }
                                ClientMessage::Resize { cols, rows } => {
                                    let _ = set_winsize(master_fd, cols, rows);
                                }
                                ClientMessage::Kill => break,
                            }
                        }
                    }
                    Message::Binary(bytes) => {
                        if recv_input.send(bytes.as_ref().to_vec()).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        };

        // Drain PTY output while the client is connected. After the client
        // leaves, kill the session before joining the reader: the reader
        // blocks on its own copy of the master, and the shell holds the
        // slave open until the process group dies.
        let send_handle = tokio::spawn(send_task);
        recv_task.await;
        end_session(session_pid);
        drop(master);
        drop(input_tx);
        let _ = writer.join();
        let _ = reader.join();
        let _ = send_handle.await;
        let _ = waiter.join();
    })
}

#[cfg(unix)]
/// Stop the shell spawned by `spawn_session`.
///
/// Closing the original master does not unblock a reader that duplicated it,
/// and dropping `std::process::Child` does not kill or reap the process.
fn end_session(pid: u32) {
    if pid == 0 {
        return;
    }
    let raw = pid as libc::pid_t;
    unsafe {
        if libc::kill(-raw, libc::SIGKILL) != 0 {
            let _ = libc::kill(raw, libc::SIGKILL);
        }
    }
}

#[cfg(unix)]
const ADMIN_KEY_WAIT: Duration = Duration::from_secs(5);

#[cfg(unix)]
/// Waits for the first websocket frame and gives up at `wait`. A client that
/// never sends the admin key must not hold the upgrade task open.
async fn recv_within<T>(wait: Duration, recv: impl Future<Output = Option<T>>) -> Option<T> {
    tokio::time::timeout(wait, recv).await.unwrap_or_default()
}

#[cfg(unix)]
fn parse_admin_key(text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let key = value.get("api_key")?.as_str()?.trim();
    (!key.is_empty()).then(|| key.to_string())
}

#[cfg(unix)]
fn json_error(message: &str) -> String {
    serde_json::to_string(&ServerMessage::Error { message: message.to_string() }).unwrap()
}

#[cfg(unix)]
fn utf8(s: impl AsRef<str>) -> axum::extract::ws::Utf8Bytes {
    axum::extract::ws::Utf8Bytes::from(s.as_ref().to_string())
}

#[cfg(unix)]
fn spawn_session(policy: &SandboxPolicy) -> Result<(OwnedFd, std::process::Child), String> {
    let shell = sandbox::prepare_interactive_shell(policy)?;
    let pty = nix::pty::openpty(None::<&nix::pty::Winsize>, None::<&nix::sys::termios::Termios>)
        .map_err(|e| format!("opening pty: {e}"))?;
    let (master, slave) = (pty.master, pty.slave);
    let slave_fd = slave.as_raw_fd();
    let stdin = unsafe { Stdio::from_raw_fd(dup_fd(slave_fd)?) };
    let stdout = unsafe { Stdio::from_raw_fd(dup_fd(slave_fd)?) };
    let stderr = unsafe { Stdio::from_raw_fd(dup_fd(slave_fd)?) };
    let mut cmd = Command::new(&shell.program);
    cmd.args(&shell.args)
        .env_clear()
        .current_dir(&policy.root)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr);
    for (key, value) in &shell.env {
        cmd.env(key, value);
    }
    unsafe {
        cmd.pre_exec(move || {
            let _ = libc::setsid();
            let _ = libc::ioctl(slave_fd, libc::TIOCSCTTY, 0);
            Ok(())
        })
    };
    drop(slave);
    let child = cmd.spawn().map_err(|e| format!("spawning shell: {e}"))?;
    Ok((master, child))
}

#[cfg(unix)]
fn dup_fd(fd: RawFd) -> Result<RawFd, String> {
    let dup = unsafe { libc::dup(fd) };
    if dup < 0 {
        return Err(format!("duplicating pty slave fd: {}", std::io::Error::last_os_error()));
    }
    Ok(dup)
}

#[cfg(unix)]
fn set_winsize(fd: RawFd, cols: u16, rows: u16) -> std::io::Result<()> {
    unsafe {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = libc::ioctl(fd, libc::TIOCSWINSZ, &ws);
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read;
    use std::time::Duration;

    fn process_alive(pid: u32) -> bool {
        pid != 0 && unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    fn join_within<T: Send + 'static>(handle: std::thread::JoinHandle<T>, timeout: Duration) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = handle.join();
            let _ = tx.send(());
        });
        rx.recv_timeout(timeout).is_ok()
    }

    #[tokio::test]
    async fn a_missing_admin_key_stops_waiting_at_the_deadline() {
        assert_eq!(ADMIN_KEY_WAIT, Duration::from_secs(5));
        let started = std::time::Instant::now();
        let pending = std::future::pending::<Option<()>>();
        let got = recv_within(Duration::from_millis(50), pending).await;
        assert!(got.is_none());
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(2), "waited {elapsed:?}");
    }

    #[test]
    fn disconnect_kills_the_shell_while_a_reader_still_holds_the_master() {
        let dir = tempfile::tempdir().unwrap();
        let (master, mut child) = spawn_session(&host_shell_policy(dir.path())).unwrap();
        let pid = child.id();
        let reader_fd = dup_fd(master.as_raw_fd()).unwrap();
        let reader = std::thread::spawn(move || {
            let mut file = unsafe { std::fs::File::from_raw_fd(reader_fd) };
            let mut buf = [0u8; 64];
            loop {
                match file.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        });
        let waiter = std::thread::spawn(move || {
            let _ = child.wait();
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(process_alive(pid), "shell exited before disconnect");
        // Keep `master` open. The reader has the other copy, so dropping the
        // original descriptor would not be what unblocks it.
        end_session(pid);
        assert!(join_within(reader, Duration::from_secs(2)), "reader still blocked after disconnect");
        assert!(join_within(waiter, Duration::from_secs(2)), "shell was not reaped");
        assert!(!process_alive(pid), "shell still running");
        drop(master);
    }

    fn host_shell_policy(root: &std::path::Path) -> SandboxPolicy {
        SandboxPolicy {
            root: root.to_path_buf(),
            denied: vec![],
            command_timeout: Duration::from_secs(5),
            max_output: 1024,
            max_write: 1024,
            bwrap: false,
            allow_host_shell: true,
        }
    }

    #[test]
    fn a_host_shell_does_not_inherit_the_daemon_environment() {
        let dir = tempfile::tempdir().unwrap();
        let marker = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| "CARGO_MANIFEST_DIR".into());
        let refused = SandboxPolicy { bwrap: false, allow_host_shell: false, ..host_shell_policy(dir.path()) };
        let err = spawn_session(&refused).unwrap_err();
        assert!(err.contains("host shell is disabled"), "{err}");
        let (master, mut child) = spawn_session(&host_shell_policy(dir.path())).unwrap();
        let pid = child.id();
        let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        let text = String::from_utf8_lossy(&environ);
        end_session(pid);
        let _ = child.wait();
        drop(master);
        assert!(!text.contains(&marker), "{text}");
        assert!(text.contains("HOME="), "{text}");
    }
}
