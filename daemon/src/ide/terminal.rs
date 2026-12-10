//! Integrated terminal: persistent pseudo-terminal sessions over HTTP + WebSocket.
//!
//! PTY lifetimes are decoupled from WebSocket lifetimes: shells stay alive across
//! browser refreshes, tab switches, or brief Tailscale drops, and retain a
//! 128 KB monotonic sequence-indexed ring buffer for delta replay on reconnect.
//!
//! Security & confinement:
//! - REST session endpoints require the admin API key.
//! - WebSocket connections authenticate via `Authorization: Bearer <admin_key>`
//!   or the first frame `{"api_key":"..."}`.
//! - Endpoints are restricted to loopback unless `ide.allow_remote` is enabled.
//! - Shells run inside bubblewrap when available, or host shell only when
//!   `tools.allow_host_shell` is enabled, with a cleared environment.

use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};

use crate::data::gateway::{api_error, GatewayState};
use crate::data::orchestrate::{is_loopback_origin, origin_allowed};
use crate::tools::sandbox::{self, SandboxPolicy};

#[cfg(unix)]
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::process::CommandExt;

pub const SCROLLBACK_CAPACITY_BYTES: usize = 128 * 1024;
const BROADCAST_CAPACITY: usize = 512;
const ADMIN_KEY_WAIT: Duration = Duration::from_secs(5);
const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;

// ---------------------------------------------------------------------------
// Bounded 128 KB Scrollback Ring Buffer with Monotonic Sequence IDs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputChunk {
    pub seq: u64,
    pub data: Vec<u8>,
}

#[derive(Debug)]
pub struct ScrollbackRingBuffer {
    capacity: usize,
    chunks: VecDeque<OutputChunk>,
    total_bytes: usize,
    next_seq: u64,
}

impl Default for ScrollbackRingBuffer {
    fn default() -> Self {
        Self::new(SCROLLBACK_CAPACITY_BYTES)
    }
}

fn trim_leading_utf8_continuations(bytes: &[u8]) -> &[u8] {
    let mut idx = 0;
    while idx < bytes.len() && idx < 3 && (bytes[idx] & 0xC0) == 0x80 {
        idx += 1;
    }
    &bytes[idx..]
}

impl ScrollbackRingBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            chunks: VecDeque::new(),
            total_bytes: 0,
            next_seq: 1,
        }
    }

    pub fn push(&mut self, mut data: Vec<u8>) -> Option<OutputChunk> {
        if data.is_empty() {
            return None;
        }
        if data.len() > self.capacity {
            let start = data.len() - self.capacity;
            data = trim_leading_utf8_continuations(&data[start..]).to_vec();
            if data.is_empty() {
                return None;
            }
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.total_bytes = self.total_bytes.saturating_add(data.len());
        let chunk = OutputChunk { seq, data };
        self.chunks.push_back(chunk.clone());

        while self.total_bytes > self.capacity {
            if let Some(evicted) = self.chunks.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.data.len());
            } else {
                self.total_bytes = 0;
                break;
            }
        }
        Some(chunk)
    }

    pub fn since(&self, last_seq: u64) -> Vec<OutputChunk> {
        if last_seq >= self.last_seq() {
            return Vec::new();
        }
        self.chunks
            .iter()
            .filter(|chunk| chunk.seq > last_seq)
            .cloned()
            .collect()
    }

    pub fn oldest_seq(&self) -> Option<u64> {
        self.chunks.front().map(|chunk| chunk.seq)
    }

    pub fn last_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

// ---------------------------------------------------------------------------
// Cross-Platform Process-Group / Job-Object Cleanup
// ---------------------------------------------------------------------------

pub trait CleanupHook: Send + Sync {
    fn terminate_tree(&self, pid: u32);
}

#[derive(Debug, Default)]
pub struct PlatformProcessCleanup;

impl CleanupHook for PlatformProcessCleanup {
    fn terminate_tree(&self, pid: u32) {
        end_session(pid);
    }
}

#[cfg(target_os = "linux")]
fn collect_session_tree_pids(root_pid: u32) -> Vec<libc::pid_t> {
    let root = root_pid as libc::pid_t;
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return vec![root];
    };
    let mut children_map: HashMap<libc::pid_t, Vec<libc::pid_t>> = HashMap::new();
    let mut same_group_or_session: Vec<libc::pid_t> = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(pid) = name.parse::<libc::pid_t>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(rparen) = stat.rfind(')') else {
            continue;
        };
        let rest = stat[rparen + 1..].trim();
        let mut fields = rest.split_whitespace();
        let _state = fields.next();
        let ppid = fields.next().and_then(|s| s.parse::<libc::pid_t>().ok());
        let pgrp = fields.next().and_then(|s| s.parse::<libc::pid_t>().ok());
        let sid = fields.next().and_then(|s| s.parse::<libc::pid_t>().ok());
        if let Some(ppid) = ppid {
            children_map.entry(ppid).or_default().push(pid);
        }
        if pgrp == Some(root) || sid == Some(root) {
            same_group_or_session.push(pid);
        }
    }
    let mut collected = std::collections::HashSet::new();
    let mut stack = vec![root];
    stack.extend(same_group_or_session);
    while let Some(pid) = stack.pop() {
        if pid > 0 && collected.insert(pid)
            && let Some(kids) = children_map.get(&pid)
        {
            stack.extend(kids.iter().copied());
        }
    }
    collected.into_iter().collect()
}

#[cfg(unix)]
fn end_session(pid: u32) {
    if pid == 0 {
        return;
    }
    let raw = pid as libc::pid_t;
    #[cfg(target_os = "linux")]
    let targets = collect_session_tree_pids(pid);
    unsafe {
        if libc::kill(-raw, libc::SIGKILL) != 0 {
            let _ = libc::kill(raw, libc::SIGKILL);
        }
        #[cfg(target_os = "linux")]
        for target in targets {
            let _ = libc::kill(target, libc::SIGKILL);
        }
    }
}

#[cfg(target_os = "windows")]
mod win_job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    type Handle = *mut c_void;
    type Bool = i32;
    type Dword = u32;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: Dword,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: Dword,
        affinity: usize,
        priority_class: Dword,
        scheduling_class: Dword,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> Handle;
        fn SetInformationJobObject(
            h_job: Handle,
            job_object_information_class: i32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: Dword,
        ) -> Bool;
        fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> Bool;
        fn TerminateJobObject(h_job: Handle, u_exit_code: u32) -> Bool;
        fn CloseHandle(h_object: Handle) -> Bool;
    }

    pub struct WindowsJobObject {
        handle: Handle,
    }

    unsafe impl Send for WindowsJobObject {}
    unsafe impl Sync for WindowsJobObject {}

    impl WindowsJobObject {
        pub fn new_kill_on_close() -> Option<Self> {
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if handle.is_null() {
                    return None;
                }
                let mut info = JobObjectExtendedLimitInformation::default();
                info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&raw const info).cast::<c_void>(),
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as Dword,
                );
                if ok == 0 {
                    let _ = CloseHandle(handle);
                    return None;
                }
                Some(Self { handle })
            }
        }

        pub fn assign_child(&self, child: &std::process::Child) -> bool {
            unsafe { AssignProcessToJobObject(self.handle, child.as_raw_handle().cast::<c_void>()) != 0 }
        }

        pub fn terminate(&self) {
            unsafe {
                let _ = TerminateJobObject(self.handle, 1);
            }
        }
    }

    impl Drop for WindowsJobObject {
        fn drop(&mut self) {
            unsafe {
                if !self.handle.is_null() {
                    let _ = TerminateJobObject(self.handle, 1);
                    let _ = CloseHandle(self.handle);
                    self.handle = std::ptr::null_mut();
                }
            }
        }
    }
}

#[cfg(not(unix))]
fn end_session(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

// ---------------------------------------------------------------------------
// Session Types & Persistent Registry
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalSessionInfo {
    pub session_id: String,
    pub node_id: String,
    pub shell: String,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub created_at: i64,
    pub attached_clients: usize,
    pub last_seq: u64,
    pub alive: bool,
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CreateSessionRequest {
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub shell: Option<String>,
    pub cwd: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum TerminalBroadcast {
    Output { seq: u64, data: Vec<u8> },
    Exit { code: Option<i32> },
}

pub struct TerminalSession {
    pub session_id: String,
    pub node_id: String,
    pub shell: String,
    pub cwd: String,
    pub created_at: i64,
    cols: AtomicU16,
    rows: AtomicU16,
    attached_clients: AtomicUsize,
    killed: AtomicBool,
    pid: u32,
    scrollback: Mutex<ScrollbackRingBuffer>,
    exit_state: Mutex<Option<Option<i32>>>,
    output_tx: broadcast::Sender<TerminalBroadcast>,
    input_tx: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    cleanup: Arc<dyn CleanupHook>,
    #[cfg(unix)]
    master: Mutex<Option<OwnedFd>>,
    #[cfg(target_os = "windows")]
    win_job: Mutex<Option<win_job::WindowsJobObject>>,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

impl TerminalSession {
    pub fn info(&self) -> TerminalSessionInfo {
        let last_seq = self.scrollback.lock().unwrap().last_seq();
        let exit_opt = *self.exit_state.lock().unwrap();
        let alive = exit_opt.is_none() && !self.killed.load(Ordering::Relaxed);
        TerminalSessionInfo {
            session_id: self.session_id.clone(),
            node_id: self.node_id.clone(),
            shell: self.shell.clone(),
            cwd: self.cwd.clone(),
            cols: self.cols.load(Ordering::Relaxed),
            rows: self.rows.load(Ordering::Relaxed),
            created_at: self.created_at,
            attached_clients: self.attached_clients.load(Ordering::Relaxed),
            last_seq,
            alive,
            exit_code: exit_opt.flatten(),
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let cols = cols.clamp(10, 500);
        let rows = rows.clamp(4, 200);
        self.cols.store(cols, Ordering::Relaxed);
        self.rows.store(rows, Ordering::Relaxed);
        #[cfg(unix)]
        {
            if let Some(fd) = self.master.lock().unwrap().as_ref() {
                let _ = set_winsize(fd.as_raw_fd(), cols, rows);
            }
        }
    }

    pub fn input_sender(&self) -> Option<mpsc::Sender<Vec<u8>>> {
        self.input_tx.lock().unwrap().clone()
    }

    pub(crate) fn subscribe_for_attach(
        &self,
        last_seq: u64,
    ) -> (
        TerminalSessionInfo,
        Vec<OutputChunk>,
        broadcast::Receiver<TerminalBroadcast>,
        Option<Option<i32>>,
    ) {
        // Subscribe before reading scrollback so concurrent chunks cannot fall into a gap.
        let rx = self.output_tx.subscribe();
        let replay = self.scrollback.lock().unwrap().since(last_seq);
        let exit_state = *self.exit_state.lock().unwrap();
        let info = self.info();
        (info, replay, rx, exit_state)
    }

    pub fn replay_since(&self, last_seq: u64) -> Vec<OutputChunk> {
        self.scrollback.lock().unwrap().since(last_seq)
    }

    pub fn push_output(&self, bytes: Vec<u8>) {
        let chunk = self.scrollback.lock().unwrap().push(bytes);
        if let Some(chunk) = chunk {
            let _ = self.output_tx.send(TerminalBroadcast::Output {
                seq: chunk.seq,
                data: chunk.data,
            });
        }
    }

    pub fn mark_exited(&self, code: Option<i32>) {
        let _ = self.input_tx.lock().unwrap().take();
        #[cfg(unix)]
        {
            let _ = self.master.lock().unwrap().take();
        }
        let mut guard = self.exit_state.lock().unwrap();
        if guard.is_none() {
            *guard = Some(code);
            drop(guard);
            let _ = self.output_tx.send(TerminalBroadcast::Exit { code });
        }
    }

    pub fn kill(&self) {
        if self.killed.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.input_tx.lock().unwrap().take();
        #[cfg(target_os = "windows")]
        if let Some(job) = self.win_job.lock().unwrap().take() {
            job.terminate();
        }
        self.cleanup.terminate_tree(self.pid);
        #[cfg(unix)]
        {
            let _ = self.master.lock().unwrap().take();
        }
        let mut guard = self.exit_state.lock().unwrap();
        if guard.is_none() {
            *guard = Some(None);
            drop(guard);
            let _ = self.output_tx.send(TerminalBroadcast::Exit { code: None });
        }
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.kill();
        let current = std::thread::current().id();
        let handles: Vec<_> = self.threads.lock().unwrap().drain(..).collect();
        for handle in handles {
            if handle.thread().id() != current {
                let _ = handle.join();
            }
        }
    }
}

pub struct TerminalSessionRegistry {
    sessions: RwLock<HashMap<String, Arc<TerminalSession>>>,
    cleanup: Arc<dyn CleanupHook>,
}

impl Default for TerminalSessionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalSessionRegistry {
    pub fn new() -> Self {
        Self::with_cleanup(Arc::new(PlatformProcessCleanup))
    }

    pub fn with_cleanup(cleanup: Arc<dyn CleanupHook>) -> Self {
        Self {
            sessions: RwLock::new(HashMap::new()),
            cleanup,
        }
    }

    pub fn create_session(
        &self,
        node_id: String,
        policy: &SandboxPolicy,
        req: CreateSessionRequest,
    ) -> Result<Arc<TerminalSession>, String> {
        let cols = req.cols.unwrap_or(DEFAULT_COLS).clamp(10, 500);
        let rows = req.rows.unwrap_or(DEFAULT_ROWS).clamp(4, 200);
        let cwd_path = req.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(PathBuf::from);
        let session = spawn_persistent_session(
            node_id,
            policy,
            req.shell.as_deref(),
            cwd_path.as_deref(),
            cols,
            rows,
            Arc::clone(&self.cleanup),
        )?;
        let id = session.session_id.clone();
        self.sessions.write().unwrap().insert(id, Arc::clone(&session));
        Ok(session)
    }

    pub fn list_sessions(&self) -> Vec<TerminalSessionInfo> {
        let mut items: Vec<TerminalSessionInfo> = self
            .sessions
            .read()
            .unwrap()
            .values()
            .map(|s| s.info())
            .collect();
        items.sort_by_key(|s| s.created_at);
        items
    }

    pub fn get_session(&self, session_id: &str) -> Option<Arc<TerminalSession>> {
        self.sessions.read().unwrap().get(session_id).cloned()
    }

    pub fn delete_session(&self, session_id: &str) -> bool {
        let removed = self.sessions.write().unwrap().remove(session_id);
        if let Some(session) = removed {
            session.kill();
            true
        } else {
            false
        }
    }

    pub fn kill_all(&self) {
        let all: Vec<Arc<TerminalSession>> = self
            .sessions
            .write()
            .unwrap()
            .drain()
            .map(|(_, s)| s)
            .collect();
        for session in all {
            session.kill();
        }
    }
}

impl Drop for TerminalSessionRegistry {
    fn drop(&mut self) {
        self.kill_all();
    }
}

// ---------------------------------------------------------------------------
// Platform Session Spawning
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn spawn_persistent_session(
    node_id: String,
    policy: &SandboxPolicy,
    preferred_shell: Option<&str>,
    cwd_override: Option<&std::path::Path>,
    cols: u16,
    rows: u16,
    cleanup: Arc<dyn CleanupHook>,
) -> Result<Arc<TerminalSession>, String> {
    let shell_spec = sandbox::prepare_interactive_shell_with_options(policy, preferred_shell, cwd_override)?;
    let winsize = nix::pty::Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = nix::pty::openpty(Some(&winsize), None::<&nix::sys::termios::Termios>)
        .map_err(|e| format!("opening pty: {e}"))?;
    let (master, slave) = (pty.master, pty.slave);
    set_cloexec(master.as_raw_fd());
    set_cloexec(slave.as_raw_fd());
    let slave_fd = slave.as_raw_fd();
    let stdin = unsafe { std::process::Stdio::from_raw_fd(dup_fd(slave_fd)?) };
    let stdout = unsafe { std::process::Stdio::from_raw_fd(dup_fd(slave_fd)?) };
    let stderr = unsafe { std::process::Stdio::from_raw_fd(dup_fd(slave_fd)?) };

    let mut cmd = std::process::Command::new(&shell_spec.program);
    cmd.args(&shell_spec.args)
        .env_clear()
        .current_dir(&shell_spec.cwd)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr);
    for (key, value) in &shell_spec.env {
        cmd.env(key, value);
    }
    unsafe {
        cmd.pre_exec(move || {
            let _ = libc::setsid();
            let _ = libc::ioctl(slave_fd, libc::TIOCSCTTY as libc::c_ulong, 0);
            Ok(())
        });
    }
    drop(slave);
    let mut child = cmd.spawn().map_err(|e| format!("spawning shell: {e}"))?;
    let pid = child.id();

    let master_fd = master.as_raw_fd();
    let (reader_file, writer_file) = match (dup_fd(master_fd), dup_fd(master_fd)) {
        (Ok(r), Ok(w)) => unsafe {
            (std::fs::File::from_raw_fd(r), std::fs::File::from_raw_fd(w))
        },
        _ => {
            cleanup.terminate_tree(pid);
            let _ = child.wait();
            return Err("failed to allocate terminal descriptors".into());
        }
    };

    let (input_tx, mut input_rx) = mpsc::channel::<Vec<u8>>(128);
    let (output_tx, _) = broadcast::channel(BROADCAST_CAPACITY);

    let session = Arc::new(TerminalSession {
        session_id: uuid::Uuid::new_v4().to_string(),
        node_id,
        shell: shell_spec.display_shell,
        cwd: shell_spec.cwd.display().to_string(),
        created_at: chrono::Utc::now().timestamp_millis(),
        cols: AtomicU16::new(cols),
        rows: AtomicU16::new(rows),
        attached_clients: AtomicUsize::new(0),
        killed: AtomicBool::new(false),
        pid,
        scrollback: Mutex::new(ScrollbackRingBuffer::new(SCROLLBACK_CAPACITY_BYTES)),
        exit_state: Mutex::new(None),
        output_tx,
        input_tx: Mutex::new(Some(input_tx)),
        cleanup,
        master: Mutex::new(Some(master)),
        threads: Mutex::new(Vec::new()),
    });

    let writer_handle = match std::thread::Builder::new()
        .name(format!("pty-writer-{}", &session.session_id[..8]))
        .spawn(move || {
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
        }) {
        Ok(h) => h,
        Err(e) => {
            session.kill();
            let _ = child.wait();
            return Err(format!("spawning PTY writer thread: {e}"));
        }
    };

    let session_for_reader = Arc::clone(&session);
    let reader_handle = match std::thread::Builder::new()
        .name(format!("pty-reader-{}", &session.session_id[..8]))
        .spawn(move || {
            let mut file = reader_file;
            let mut buf = [0u8; 4096];
            loop {
                match file.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        session_for_reader.push_output(buf[..n].to_vec());
                    }
                }
            }
        }) {
        Ok(h) => h,
        Err(e) => {
            session.kill();
            let _ = writer_handle.join();
            let _ = child.wait();
            return Err(format!("spawning PTY reader thread: {e}"));
        }
    };

    let session_for_waiter = Arc::clone(&session);
    let waiter_handle = match std::thread::Builder::new()
        .name(format!("pty-waiter-{}", &session.session_id[..8]))
        .spawn(move || {
            let code = child.wait().ok().and_then(|s| s.code());
            session_for_waiter.mark_exited(code);
        }) {
        Ok(h) => h,
        Err(e) => {
            session.kill();
            let _ = writer_handle.join();
            let _ = reader_handle.join();
            return Err(format!("spawning PTY waiter thread: {e}"));
        }
    };

    session
        .threads
        .lock()
        .unwrap()
        .extend([writer_handle, reader_handle, waiter_handle]);
    Ok(session)
}

#[cfg(not(unix))]
fn spawn_persistent_session(
    node_id: String,
    policy: &SandboxPolicy,
    preferred_shell: Option<&str>,
    cwd_override: Option<&std::path::Path>,
    cols: u16,
    rows: u16,
    cleanup: Arc<dyn CleanupHook>,
) -> Result<Arc<TerminalSession>, String> {
    let shell_spec = sandbox::prepare_interactive_shell_with_options(policy, preferred_shell, cwd_override)?;
    let mut cmd = std::process::Command::new(&shell_spec.program);
    cmd.args(&shell_spec.args)
        .env_clear()
        .current_dir(&shell_spec.cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (key, value) in &shell_spec.env {
        cmd.env(key, value);
    }
    let mut child = cmd.spawn().map_err(|e| format!("spawning shell: {e}"))?;
    let pid = child.id();

    #[cfg(target_os = "windows")]
    let win_job = {
        let job = win_job::WindowsJobObject::new_kill_on_close();
        if let Some(ref j) = job {
            let _ = j.assign_child(&child);
        }
        job
    };

    let Some(mut child_stdin) = child.stdin.take() else {
        cleanup.terminate_tree(pid);
        let _ = child.wait();
        return Err("missing child stdin".to_string());
    };
    let child_stdout = child.stdout.take();
    let child_stderr = child.stderr.take();

    let (input_tx, mut input_rx) = mpsc::channel::<Vec<u8>>(128);
    let (output_tx, _) = broadcast::channel(BROADCAST_CAPACITY);

    let session = Arc::new(TerminalSession {
        session_id: uuid::Uuid::new_v4().to_string(),
        node_id,
        shell: shell_spec.display_shell,
        cwd: shell_spec.cwd.display().to_string(),
        created_at: chrono::Utc::now().timestamp_millis(),
        cols: AtomicU16::new(cols),
        rows: AtomicU16::new(rows),
        attached_clients: AtomicUsize::new(0),
        killed: AtomicBool::new(false),
        pid,
        scrollback: Mutex::new(ScrollbackRingBuffer::new(SCROLLBACK_CAPACITY_BYTES)),
        exit_state: Mutex::new(None),
        output_tx,
        input_tx: Mutex::new(Some(input_tx)),
        cleanup,
        #[cfg(target_os = "windows")]
        win_job: Mutex::new(win_job),
        threads: Mutex::new(Vec::new()),
    });

    let writer_handle = std::thread::spawn(move || {
        while let Some(bytes) = input_rx.blocking_recv() {
            if child_stdin.write_all(&bytes).is_err() {
                return;
            }
            let _ = child_stdin.flush();
        }
    });

    let mut threads = vec![writer_handle];
    if let Some(mut out) = child_stdout {
        let s = Arc::clone(&session);
        threads.push(std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match out.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => s.push_output(buf[..n].to_vec()),
                }
            }
        }));
    }
    if let Some(mut err) = child_stderr {
        let s = Arc::clone(&session);
        threads.push(std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match err.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => s.push_output(buf[..n].to_vec()),
                }
            }
        }));
    }
    let s_wait = Arc::clone(&session);
    threads.push(std::thread::spawn(move || {
        let code = child.wait().ok().and_then(|s| s.code());
        s_wait.mark_exited(code);
    }));
    session.threads.lock().unwrap().extend(threads);
    Ok(session)
}

#[cfg(unix)]
fn set_cloexec(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

#[cfg(unix)]
fn dup_fd(fd: RawFd) -> Result<RawFd, String> {
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(format!(
            "duplicating pty fd: {}",
            std::io::Error::last_os_error()
        ));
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

// ---------------------------------------------------------------------------
// HTTP Session Registry API & WebSocket Attach Handler
// ---------------------------------------------------------------------------

pub fn rest_router() -> axum::Router<GatewayState> {
    axum::Router::new()
        .route("/api/terminal/sessions", get(list_sessions_handler).post(create_session_handler))
        .route("/api/terminal/sessions/{id}", delete(delete_session_handler))
}

pub fn ws_router() -> axum::Router<GatewayState> {
    axum::Router::new()
        .route("/api/terminal/ws", get(terminal_ws))
        .route("/api/terminal", get(terminal_ws))
}

/// Combined router kept for callers/tests mounting terminal routes without split auth.
pub fn router() -> axum::Router<GatewayState> {
    rest_router().merge(ws_router())
}

async fn list_sessions_handler(State(state): State<GatewayState>) -> Response {
    let sessions = state.terminals.list_sessions();
    axum::Json(serde_json::json!({ "sessions": sessions })).into_response()
}

async fn create_session_handler(
    State(state): State<GatewayState>,
    body: Option<axum::Json<CreateSessionRequest>>,
) -> Response {
    let req = body.map(|b| b.0).unwrap_or_default();
    let mut policy = state.tools.sandbox_policy();
    policy.root = state.ide_workspace.root();
    let node_id = state.swarm.identity().to_hex();
    let registry = Arc::clone(&state.terminals);
    let res = tokio::task::spawn_blocking(move || registry.create_session(node_id, &policy, req)).await;
    match res {
        Ok(Ok(session)) => (StatusCode::CREATED, axum::Json(session.info())).into_response(),
        Ok(Err(err)) => api_error(StatusCode::BAD_REQUEST, err),
        Err(err) => api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("spawn task failed: {err}")),
    }
}

async fn delete_session_handler(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Response {
    let registry = Arc::clone(&state.terminals);
    let sid = id.clone();
    let deleted = tokio::task::spawn_blocking(move || registry.delete_session(&sid))
        .await
        .unwrap_or(false);
    if deleted {
        axum::Json(serde_json::json!({ "ok": true, "session_id": id })).into_response()
    } else {
        api_error(StatusCode::NOT_FOUND, format!("terminal session '{id}' not found"))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
enum ClientMessage {
    #[serde(rename = "input")]
    Input { text: String },
    #[serde(rename = "resize")]
    Resize { cols: u16, rows: u16 },
    #[serde(rename = "kill")]
    Kill,
    #[serde(rename = "ping")]
    Ping,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
enum ServerMessage {
    #[serde(rename = "ready")]
    Ready {
        session_id: String,
        node_id: String,
        shell: String,
        cwd: String,
        cols: u16,
        rows: u16,
        last_seq: u64,
    },
    #[serde(rename = "output")]
    Output { seq: u64, text: String },
    #[serde(rename = "exit")]
    Exit { code: Option<i32> },
    #[serde(rename = "error")]
    Error { message: String },
    #[serde(rename = "pong")]
    Pong,
}

struct AttachedClientGuard(Arc<TerminalSession>);

impl AttachedClientGuard {
    fn new(session: Arc<TerminalSession>) -> Self {
        session.attached_clients.fetch_add(1, Ordering::Relaxed);
        Self(session)
    }
}

impl Drop for AttachedClientGuard {
    fn drop(&mut self) {
        self.0.attached_clients.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn terminal_ws(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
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

    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(|s| s.trim().to_string());

    let requested_session_id = query
        .get("session_id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let last_seq = query
        .get("last_seq")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let init_cols = query.get("cols").and_then(|s| s.parse::<u16>().ok());
    let init_rows = query.get("rows").and_then(|s| s.parse::<u16>().ok());
    let init_shell = query.get("shell").cloned();

    let auth = Arc::clone(&state.auth);
    let registry = Arc::clone(&state.terminals);
    let node_id = state.swarm.identity().to_hex();
    let mut policy = state.tools.sandbox_policy();
    policy.root = state.ide_workspace.root();

    ws.on_upgrade(move |mut socket| async move {
        if auth.enabled {
            let header_ok = bearer
                .as_deref()
                .is_some_and(|k| auth.check_admin_key(Some(k)));
            if !header_ok {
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
                        let _ = socket
                            .send(Message::Text(utf8(json_error("invalid or missing admin key"))))
                            .await;
                        let _ = socket.close().await;
                        return;
                    }
                }
            }
        }

        let session = match requested_session_id {
            Some(ref sid) => match registry.get_session(sid) {
                Some(existing) => existing,
                None => {
                    let _ = socket
                        .send(Message::Text(utf8(json_error(&format!(
                            "terminal session '{sid}' not found"
                        )))))
                        .await;
                    let _ = socket.close().await;
                    return;
                }
            },
            None => {
                let req = CreateSessionRequest {
                    cols: init_cols,
                    rows: init_rows,
                    shell: init_shell,
                    cwd: None,
                };
                let reg_spawn = Arc::clone(&registry);
                match tokio::task::spawn_blocking(move || reg_spawn.create_session(node_id, &policy, req)).await {
                    Ok(Ok(created)) => created,
                    Ok(Err(e)) => {
                        let _ = socket
                            .send(Message::Text(utf8(json_error(&format!(
                                "failed to start terminal: {e}"
                            )))))
                            .await;
                        let _ = socket.close().await;
                        return;
                    }
                    Err(e) => {
                        let _ = socket
                            .send(Message::Text(utf8(json_error(&format!(
                                "terminal spawn task failed: {e}"
                            )))))
                            .await;
                        let _ = socket.close().await;
                        return;
                    }
                }
            }
        };

        if let (Some(c), Some(r)) = (init_cols, init_rows) {
            session.resize(c, r);
        }

        let _attach_guard = AttachedClientGuard::new(Arc::clone(&session));
        let (info, replay, mut rx, exit_state) = session.subscribe_for_attach(last_seq);
        let (mut sink, mut stream) = socket.split();

        let ready_msg = serde_json::to_string(&ServerMessage::Ready {
            session_id: info.session_id,
            node_id: info.node_id,
            shell: info.shell,
            cwd: info.cwd,
            cols: info.cols,
            rows: info.rows,
            last_seq: info.last_seq,
        })
        .unwrap();
        if sink.send(Message::Text(utf8(ready_msg))).await.is_err() {
            return;
        }

        let mut highest_sent_seq = last_seq;
        for chunk in replay {
            highest_sent_seq = highest_sent_seq.max(chunk.seq);
            let text = String::from_utf8_lossy(&chunk.data).to_string();
            let frame = serde_json::to_string(&ServerMessage::Output {
                seq: chunk.seq,
                text,
            })
            .unwrap();
            if sink.send(Message::Text(utf8(frame))).await.is_err() {
                return;
            }
        }

        if let Some(code) = exit_state {
            let frame = serde_json::to_string(&ServerMessage::Exit { code }).unwrap();
            let _ = sink.send(Message::Text(utf8(frame))).await;
            let _ = sink.close().await;
            return;
        }

        let (pong_tx, mut pong_rx) = mpsc::channel::<()>(8);
        let session_for_send = Arc::clone(&session);

        let send_task = async move {
            loop {
                tokio::select! {
                    biased;
                    _ = pong_rx.recv() => {
                        let frame = serde_json::to_string(&ServerMessage::Pong).unwrap();
                        if sink.send(Message::Text(utf8(frame))).await.is_err() {
                            break;
                        }
                    }
                    event = rx.recv() => {
                        match event {
                            Ok(TerminalBroadcast::Output { seq, data }) => {
                                if seq <= highest_sent_seq {
                                    continue;
                                }
                                highest_sent_seq = seq;
                                let text = String::from_utf8_lossy(&data).to_string();
                                let frame = serde_json::to_string(&ServerMessage::Output { seq, text }).unwrap();
                                if sink.send(Message::Text(utf8(frame))).await.is_err() {
                                    break;
                                }
                            }
                            Ok(TerminalBroadcast::Exit { code }) => {
                                let frame = serde_json::to_string(&ServerMessage::Exit { code }).unwrap();
                                let _ = sink.send(Message::Text(utf8(frame))).await;
                                break;
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                let missed = session_for_send.replay_since(highest_sent_seq);
                                let mut send_failed = false;
                                for chunk in missed {
                                    if chunk.seq <= highest_sent_seq {
                                        continue;
                                    }
                                    highest_sent_seq = chunk.seq;
                                    let text = String::from_utf8_lossy(&chunk.data).to_string();
                                    let frame = serde_json::to_string(&ServerMessage::Output {
                                        seq: chunk.seq,
                                        text,
                                    })
                                    .unwrap();
                                    if sink.send(Message::Text(utf8(frame))).await.is_err() {
                                        send_failed = true;
                                        break;
                                    }
                                }
                                if send_failed {
                                    break;
                                }
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
            let _ = sink.close().await;
        };

        let input_tx = session.input_sender();
        let session_for_recv = Arc::clone(&session);
        let registry_for_recv = Arc::clone(&registry);
        let recv_task = async move {
            while let Some(Ok(msg)) = stream.next().await {
                match msg {
                    Message::Text(text) => {
                        if let Ok(client) = serde_json::from_str::<ClientMessage>(&text) {
                            match client {
                                ClientMessage::Input { text } => {
                                    if let Some(ref tx) = input_tx
                                        && tx.send(text.into_bytes()).await.is_err()
                                    {
                                        break;
                                    }
                                }
                                ClientMessage::Resize { cols, rows } => {
                                    session_for_recv.resize(cols, rows);
                                }
                                ClientMessage::Kill => {
                                    let reg_kill = Arc::clone(&registry_for_recv);
                                    let sid_kill = session_for_recv.session_id.clone();
                                    let _ = tokio::task::spawn_blocking(move || reg_kill.delete_session(&sid_kill)).await;
                                    break;
                                }
                                ClientMessage::Ping => {
                                    let _ = pong_tx.try_send(());
                                }
                            }
                        }
                    }
                    Message::Binary(bytes) => {
                        if let Some(ref tx) = input_tx
                            && tx.send(bytes.as_ref().to_vec()).await.is_err()
                        {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        };

        let mut send_handle = tokio::spawn(send_task);
        tokio::select! {
            _ = &mut send_handle => {}
            _ = recv_task => {
                send_handle.abort();
                let _ = send_handle.await;
            }
        }
        // Disconnecting the WebSocket intentionally detaches without killing the PTY!
    })
}

async fn recv_within<T>(wait: Duration, recv: impl Future<Output = Option<T>>) -> Option<T> {
    tokio::time::timeout(wait, recv).await.unwrap_or_default()
}

fn parse_admin_key(text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let key = value.get("api_key")?.as_str()?.trim();
    (!key.is_empty()).then(|| key.to_string())
}

fn json_error(message: &str) -> String {
    serde_json::to_string(&ServerMessage::Error {
        message: message.to_string(),
    })
    .unwrap()
}

fn utf8(s: impl AsRef<str>) -> axum::extract::ws::Utf8Bytes {
    axum::extract::ws::Utf8Bytes::from(s.as_ref().to_string())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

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
    fn scrollback_ring_buffer_wraps_at_128kb_and_replays_delta_by_seq() {
        let mut ring = ScrollbackRingBuffer::default();
        assert_eq!(ring.capacity(), 128 * 1024);

        let chunk_a = vec![b'A'; 48 * 1024];
        let chunk_b = vec![b'B'; 48 * 1024];
        let chunk_c = vec![b'C'; 48 * 1024];

        let s1 = ring.push(chunk_a).unwrap().seq;
        let s2 = ring.push(chunk_b).unwrap().seq;
        assert_eq!(ring.total_bytes(), 96 * 1024);

        // Adding another 48 KB exceeds 128 KB (144 KB -> evicts s1).
        let s3 = ring.push(chunk_c).unwrap().seq;
        assert_eq!(s1, 1);
        assert_eq!(s2, 2);
        assert_eq!(s3, 3);
        assert_eq!(ring.last_seq(), 3);
        assert!(ring.total_bytes() <= 128 * 1024);
        assert_eq!(ring.total_bytes(), 96 * 1024);

        let all_remaining = ring.since(0);
        assert_eq!(all_remaining.len(), 2);
        assert_eq!(all_remaining[0].seq, s2);
        assert_eq!(all_remaining[1].seq, s3);

        let delta = ring.since(s2);
        assert_eq!(delta.len(), 1);
        assert_eq!(delta[0].seq, s3);
        assert_eq!(delta[0].data.len(), 48 * 1024);

        assert!(ring.since(s3).is_empty());

        // Oversized single chunk > 128 KB keeps trailing 128 KB.
        let huge = vec![b'Z'; 200 * 1024];
        let s4 = ring.push(huge).unwrap().seq;
        assert_eq!(ring.total_bytes(), 128 * 1024);
        let latest = ring.since(s3);
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].seq, s4);
        assert_eq!(latest[0].data.len(), 128 * 1024);
    }

    #[test]
    fn scrollback_ring_buffer_handles_utf8_boundaries_and_all_last_seq_cases() {
        let mut ring = ScrollbackRingBuffer::default();
        // Push > 256 KB of 4-byte emoji + 3-byte box chars so wrap-around occurs.
        let pattern = "🦀═".repeat(1024);
        for _ in 0..40 {
            ring.push(pattern.as_bytes().to_vec());
        }
        assert!(ring.total_bytes() <= SCROLLBACK_CAPACITY_BYTES);
        let oldest = ring.oldest_seq().expect("oldest_seq should exist after pushes");
        assert!(oldest > 1, "expected eviction under flood, oldest={oldest}");
        let cur = ring.last_seq();

        // (a) Up-to-date: last_seq == current_seq -> empty
        assert!(ring.since(cur).is_empty());
        // Beyond current_seq -> safe empty without underflow
        assert!(ring.since(cur + 100).is_empty());

        // (b) Partial gap: replay exact missing chunks in order
        let partial = ring.since(cur - 2);
        assert_eq!(partial.len(), 2);
        assert_eq!(partial[0].seq, cur - 1);
        assert_eq!(partial[1].seq, cur);

        // (c) Fell behind eviction: last_seq < oldest_seq -> full current buffer
        let fell_behind = ring.since(oldest - 1);
        let from_zero = ring.since(0);
        assert_eq!(fell_behind, from_zero);

        // Oversized chunk starting mid-UTF-8-codepoint trims orphan continuation bytes cleanly
        let mut big_utf8 = Vec::with_capacity(200 * 1024);
        while big_utf8.len() < 200 * 1024 {
            big_utf8.extend_from_slice("🦀".as_bytes());
        }
        let trimmed = ring.push(big_utf8).unwrap();
        assert!(trimmed.data.len() <= SCROLLBACK_CAPACITY_BYTES);
        let decoded = std::str::from_utf8(&trimmed.data)
            .expect("oversized UTF-8 chunk should align to valid codepoint boundary");
        assert!(decoded.starts_with('🦀'));
    }

    #[test]
    fn attached_client_guard_decrements_on_normal_drop_and_panic() {
        let dir = tempfile::tempdir().unwrap();
        let registry = TerminalSessionRegistry::new();
        let session = registry
            .create_session("local".into(), &host_shell_policy(dir.path()), Default::default())
            .unwrap();
        let sid = session.session_id.clone();

        {
            let _g1 = AttachedClientGuard::new(Arc::clone(&session));
            let _g2 = AttachedClientGuard::new(Arc::clone(&session));
            assert_eq!(session.info().attached_clients, 2);
        }
        assert_eq!(session.info().attached_clients, 0);
        assert!(session.info().alive, "session must remain alive after client detach");

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = AttachedClientGuard::new(Arc::clone(&session));
            assert_eq!(session.info().attached_clients, 1);
            panic!("simulated websocket task panic");
        }));
        assert!(res.is_err());
        assert_eq!(session.info().attached_clients, 0);
        assert!(registry.get_session(&sid).is_some());
        assert!(registry.delete_session(&sid));
    }

    #[test]
    fn osc133_bash_rcfile_contains_all_markers() {
        let dir = tempfile::tempdir().unwrap();
        let rc = sandbox::write_osc133_bash_rcfile(dir.path()).unwrap();
        let content = std::fs::read_to_string(rc).unwrap();
        assert!(content.contains("133;A"), "{content}");
        assert!(content.contains("133;B"), "{content}");
        assert!(content.contains("133;C"), "{content}");
        assert!(content.contains("133;D;%d"), "{content}");
    }

    struct SpyCleanup(Arc<AtomicU32>);

    impl CleanupHook for SpyCleanup {
        fn terminate_tree(&self, pid: u32) {
            self.0.store(pid, Ordering::SeqCst);
            end_session(pid);
        }
    }

    #[test]
    fn session_registry_lifecycle_create_list_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let killed_pid = Arc::new(AtomicU32::new(0));
        let registry = TerminalSessionRegistry::with_cleanup(Arc::new(SpyCleanup(Arc::clone(&killed_pid))));
        let session = registry
            .create_session(
                "node-1".into(),
                &host_shell_policy(dir.path()),
                CreateSessionRequest {
                    cols: Some(120),
                    rows: Some(40),
                    shell: None,
                    cwd: None,
                },
            )
            .unwrap();
        let sid = session.session_id.clone();

        let listed = registry.list_sessions();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].session_id, sid);
        assert_eq!(listed[0].node_id, "node-1");
        assert_eq!(listed[0].cols, 120);
        assert_eq!(listed[0].rows, 40);
        assert!(listed[0].alive);

        assert!(registry.get_session(&sid).is_some());
        assert!(registry.delete_session(&sid));
        assert!(!registry.delete_session(&sid));
        assert!(registry.list_sessions().is_empty());
        assert_ne!(killed_pid.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    fn process_alive(pid: u32) -> bool {
        pid != 0 && unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    #[cfg(unix)]
    fn join_within<T: Send + 'static>(handle: std::thread::JoinHandle<T>, timeout: Duration) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = handle.join();
            let _ = tx.send(());
        });
        rx.recv_timeout(timeout).is_ok()
    }

    #[cfg(unix)]
    #[test]
    fn disconnect_kills_the_shell_while_a_reader_still_holds_the_master() {
        let dir = tempfile::tempdir().unwrap();
        let registry = TerminalSessionRegistry::new();
        let session = registry
            .create_session("local".into(), &host_shell_policy(dir.path()), Default::default())
            .unwrap();
        let pid = session.pid;
        let master_fd = session.master.lock().unwrap().as_ref().unwrap().as_raw_fd();
        let reader_fd = dup_fd(master_fd).unwrap();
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
        std::thread::sleep(Duration::from_millis(50));
        assert!(process_alive(pid), "shell exited before kill");
        assert!(registry.delete_session(&session.session_id));
        assert!(join_within(reader, Duration::from_secs(2)), "reader still blocked after kill");
        std::thread::sleep(Duration::from_millis(50));
        // Poll briefly for reaper thread to reap child so process_alive is false (not zombie).
        for _ in 0..20 {
            if !process_alive(pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!process_alive(pid), "shell still running");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_group_cleanup_kills_shell_and_descendant_processes() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("descendant.pid");
        let registry = TerminalSessionRegistry::new();
        let session = registry
            .create_session("local".into(), &host_shell_policy(dir.path()), Default::default())
            .unwrap();
        let shell_pid = session.pid;
        let tx = session.input_sender().unwrap();
        let cmd = format!("sleep 30 & echo $! > {}\n", pid_file.display());
        tx.send(cmd.into_bytes()).await.unwrap();

        let mut descendant_pid = 0u32;
        for _ in 0..40 {
            if let Ok(txt) = std::fs::read_to_string(&pid_file)
                && let Ok(parsed) = txt.trim().parse::<u32>()
                && parsed > 0
            {
                descendant_pid = parsed;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_ne!(descendant_pid, 0, "background descendant never wrote pid file");
        assert!(process_alive(descendant_pid), "descendant died before session delete");

        assert!(registry.delete_session(&session.session_id));
        for _ in 0..40 {
            if !process_alive(shell_pid) && !process_alive(descendant_pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!process_alive(shell_pid), "shell {shell_pid} survived delete");
        assert!(
            !process_alive(descendant_pid),
            "descendant {descendant_pid} survived process-group kill"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_host_shell_does_not_inherit_the_daemon_environment() {
        let dir = tempfile::tempdir().unwrap();
        let marker = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| "CARGO_MANIFEST_DIR".into());
        let refused = SandboxPolicy {
            bwrap: false,
            allow_host_shell: false,
            ..host_shell_policy(dir.path())
        };
        let registry = TerminalSessionRegistry::new();
        let err = registry
            .create_session("local".into(), &refused, Default::default())
            .err()
            .expect("refused host shell should error");
        assert!(err.contains("host shell is disabled"), "{err}");

        let session = registry
            .create_session("local".into(), &host_shell_policy(dir.path()), Default::default())
            .unwrap();
        let pid = session.pid;
        let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        let text = String::from_utf8_lossy(&environ);
        registry.delete_session(&session.session_id);
        assert!(!text.contains(&marker), "{text}");
        assert!(text.contains("HOME="), "{text}");
    }
}
