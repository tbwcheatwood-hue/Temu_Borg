//! Integrated terminal: pseudo-terminal sessions over WebSocket.
//!
//! Each WebSocket connection spawns one shell session inside a real PTY, so
//! interactive shells, line editing, and output streaming work as they would
//! in a local terminal. Sessions are gated by the admin key and run inside
//! the IDE workspace sandbox.

use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::os::unix::process::CommandExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

use crate::data::gateway::{api_error, GatewayState};
use crate::data::orchestrate::origin_allowed;

pub fn router() -> axum::Router<GatewayState> {
    axum::Router::new().route("/api/terminal", axum::routing::get(terminal_ws))
}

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
    if !origin_allowed(origin, host) {
        return api_error(StatusCode::FORBIDDEN, "websocket origin is not local");
    }
    let auth = Arc::clone(&state.auth);
    let workspace = state.ide_workspace.clone();
    ws.on_upgrade(move |socket| async move {
        let mut socket = socket;
        if auth.enabled {
            let key = match socket.recv().await {
                Some(Ok(Message::Text(text))) => parse_admin_key(&text),
                _ => return,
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

        let (master, mut child) = match spawn_session(&workspace) {
            Ok(session) => session,
            Err(e) => {
                let _ = sink.send(Message::Text(utf8(&format!("failed to start terminal: {e}")))).await;
                let _ = sink.close().await;
                return;
            }
        };

        let exit_code: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));
        let exit_watcher = exit_code.clone();
        std::thread::spawn(move || {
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
                                let _ = std::thread::park_timeout(Duration::from_millis(10));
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
                    Err(_) => return,
                }
            }
        });

        let send_task = async move {
            while let Some(bytes) = output_rx.recv().await {
                if bytes.is_empty() {
                    let code = *exit_code.lock().unwrap();
                    let _ = sink
                        .send(Message::Text(utf8(
                            &serde_json::to_string(&ServerMessage::Exit { code }).unwrap(),
                        )))
                        .await;
                    break;
                }
                let text = String::from_utf8_lossy(&bytes).to_string();
                let _ = sink
                    .send(Message::Text(utf8(
                        &serde_json::to_string(&ServerMessage::Output { text }).unwrap(),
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

        let _ = tokio::join!(send_task, recv_task);
        drop(input_tx);
        let _ = writer.join();
        let _ = reader.join();
    })
}

fn parse_admin_key(text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let key = value.get("api_key")?.as_str()?.trim();
    (!key.is_empty()).then(|| key.to_string())
}

fn json_error(message: &str) -> String {
    serde_json::to_string(&ServerMessage::Error { message: message.to_string() }).unwrap()
}

fn utf8(s: impl AsRef<str>) -> axum::extract::ws::Utf8Bytes {
    axum::extract::ws::Utf8Bytes::from(s.as_ref().to_string())
}

fn spawn_session(workspace: &PathBuf) -> Result<(OwnedFd, std::process::Child), String> {
    let pty = nix::pty::openpty(None::<&nix::pty::Winsize>, None::<&nix::sys::termios::Termios>)
        .map_err(|e| format!("opening pty: {e}"))?;
    let (master, slave) = (pty.master, pty.slave);
    let slave_fd = slave.as_raw_fd();
    let shell = shell_command();
    let stdin = unsafe { Stdio::from_raw_fd(dup_fd(slave_fd)?) };
    let stdout = unsafe { Stdio::from_raw_fd(dup_fd(slave_fd)?) };
    let stderr = unsafe { Stdio::from_raw_fd(dup_fd(slave_fd)?) };
    let mut cmd = Command::new(&shell);
    cmd.current_dir(workspace)
        .env("TERM", "xterm-256color")
        .env("HOME", workspace)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr);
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

fn dup_fd(fd: RawFd) -> Result<RawFd, String> {
    let dup = unsafe { libc::dup(fd) };
    if dup < 0 {
        return Err(format!("duplicating pty slave fd: {}", std::io::Error::last_os_error()));
    }
    Ok(dup)
}

fn shell_command() -> String {
    #[cfg(windows)]
    {
        "cmd.exe".to_string()
    }
    #[cfg(not(windows))]
    {
        std::env::var("SHELL").unwrap_or_else(|_| "sh".to_string())
    }
}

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
