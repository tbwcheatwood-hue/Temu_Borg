//! Workspace jail for file tools and a bounded command runner.
//!
//! File paths have to stay inside the workspace, including paths that go
//! through a symlink. Commands run with a timeout, an output cap, and a
//! denylist. Bubblewrap is used when it is installed so the command's view
//! of the filesystem is the workspace plus a read-only system.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

#[derive(Clone, Debug)]
pub struct SandboxPolicy {
    pub root: PathBuf,
    pub denied: Vec<String>,
    pub command_timeout: Duration,
    pub max_output: usize,
    pub max_write: usize,
    pub bwrap: bool,
    /// When bubblewrap is missing, a command runs on the host only if this is set.
    pub allow_host_shell: bool,
}

// --- Async MCP task ownership ---------------------------------------------
//
// One async MCP task can start more than one command. The owner id travels
// with the future, so deleting the task can kill every process group it
// started, immediately, without threading a token through the tool layer.

tokio::task_local! {
    /// Async MCP task id that owns the command groups started in this future.
    pub static TASK_OWNER: String;
}

type TaskGroups = std::collections::HashMap<String, Vec<i32>>;

fn task_groups() -> &'static std::sync::Mutex<TaskGroups> {
    static GROUPS: std::sync::OnceLock<std::sync::Mutex<TaskGroups>> = std::sync::OnceLock::new();
    GROUPS.get_or_init(|| std::sync::Mutex::new(TaskGroups::new()))
}

fn lock_groups() -> std::sync::MutexGuard<'static, TaskGroups> {
    task_groups()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Registration for one command group. Unregisters itself when dropped.
struct GroupRegistration {
    owner: String,
    pgid: i32,
}

impl Drop for GroupRegistration {
    fn drop(&mut self) {
        let mut groups = lock_groups();
        if let Some(list) = groups.get_mut(&self.owner) {
            list.retain(|group| *group != self.pgid);
            if list.is_empty() {
                groups.remove(&self.owner);
            }
        }
    }
}

fn register_group(owner: impl Into<String>, pgid: i32) -> GroupRegistration {
    let owner = owner.into();
    lock_groups()
        .entry(owner.clone())
        .or_default()
        .push(pgid);
    GroupRegistration { owner, pgid }
}

/// Register this command group under the async task that owns the current
/// future. Outside a task scope, nothing is registered.
fn register_for_current_task(pid: Option<u32>) -> Option<GroupRegistration> {
    let owner = TASK_OWNER.try_with(|id| id.clone()).ok()?;
    let pgid = i32::try_from(pid?).ok()?;
    Some(register_group(owner, pgid))
}

/// Kill every process group owned by one async MCP task, immediately.
/// Returns how many groups were signalled.
///
/// A tool that ran on a peer has no local group, so it reports 0; the peer
/// still enforces its own timeout.
pub fn kill_task_groups(task_id: &str) -> usize {
    let groups = lock_groups().remove(task_id).unwrap_or_default();
    let mut killed = 0;
    for pgid in groups {
        #[cfg(unix)]
        {
            // SAFETY: the group was created with `process_group(0)`, so its id
            // can never be the daemon's own group.
            if unsafe { libc::kill(-pgid, libc::SIGKILL) } == 0 {
                killed += 1;
            }
        }
        #[cfg(not(unix))]
        {
            if crate::process::force_terminate(pgid as u32) {
                killed += 1;
            }
        }
    }
    killed
}

#[cfg(test)]
mod task_group_tests {
    use super::*;

    #[cfg(unix)]
    fn spawn_sleep() -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        cmd.process_group(0);
        cmd.spawn().expect("spawning sleep")
    }

    #[cfg(unix)]
    #[test]
    fn kill_task_groups_kills_a_registered_group_immediately() {
        let mut child = spawn_sleep();
        let pid = child.id() as i32;
        let registration = register_group("task-kill", pid);
        assert_eq!(kill_task_groups("task-kill"), 1);
        let status = child.wait().expect("reaping sleep");
        assert!(
            !status.success(),
            "SIGKILL to the group must terminate the command"
        );
        drop(registration);
    }

    #[test]
    fn kill_task_groups_is_zero_for_an_unknown_task() {
        assert_eq!(kill_task_groups("no-such-task"), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_task_scope_owns_the_group_it_registers() {
        let mut child = spawn_sleep();
        let pid = child.id();
        TASK_OWNER
            .scope("task-scope".to_string(), async move {
                let _registration = register_for_current_task(Some(pid));
                assert_eq!(kill_task_groups("task-scope"), 1);
            })
            .await;
        let _ = child.wait();
    }

    #[test]
    fn outside_a_task_scope_nothing_is_registered() {
        assert!(register_for_current_task(Some(4242)).is_none());
        assert_eq!(kill_task_groups("4242"), 0);
    }
}

pub fn resolve(root: &Path, user_path: &str) -> Result<PathBuf, String> {
    if user_path.chars().any(|c| c == '\0' || c == '\n' || c == '\r') {
        return Err("path contains a control character".into());
    }
    let trimmed = user_path.trim();
    if trimmed.is_empty() {
        return Err("path is empty".into());
    }
    let root = std::fs::canonicalize(root).map_err(|e| format!("workspace unavailable: {e}"))?;
    let joined = if Path::new(trimmed).is_absolute() {
        PathBuf::from(trimmed)
    } else {
        root.join(trimmed)
    };
    let lexical = lexical_normalize(&joined);
    if lexical != root && !lexical.starts_with(&root) {
        return Err("path escapes the workspace".into());
    }
    let mut missing = Vec::new();
    let mut cursor = lexical;
    loop {
        if cursor == root {
            let mut out = root.clone();
            for part in missing.iter().rev() {
                out.push(part);
            }
            return Ok(out);
        }
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() && !cursor.exists() {
                    return Err("path escapes the workspace".into());
                }
                let real = std::fs::canonicalize(&cursor).map_err(|e| format!("path: {e}"))?;
                if real != root && !real.starts_with(&root) {
                    return Err("path escapes the workspace".into());
                }
                let mut out = real;
                for part in missing.iter().rev() {
                    out.push(part);
                }
                return Ok(out);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("path: {e}")),
        }
        let name = cursor
            .file_name()
            .ok_or_else(|| "path escapes the workspace".to_string())?
            .to_os_string();
        missing.push(name);
        if !cursor.pop() {
            return Err("path escapes the workspace".into());
        }
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

pub fn read_file(root: &Path, user_path: &str, max_output: usize) -> Result<String, String> {
    let path = resolve(root, user_path)?;
    if !path.is_file() {
        return Err(format!("{} is not a file", display_rel(root, &path)));
    }
    let mut file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    let limit = max_output.saturating_add(1);
    while bytes.len() < limit {
        let room = (limit - bytes.len()).min(chunk.len());
        match std::io::Read::read(&mut file, &mut chunk[..room]) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    if bytes.len() > max_output {
        let text = String::from_utf8_lossy(&bytes[..max_output]);
        return Ok(format!("{text}\n[truncated at {max_output} bytes]"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn write_file(root: &Path, user_path: &str, content: &str, max_write: usize) -> Result<String, String> {
    if content.len() > max_write {
        return Err(format!("content exceeds {max_write} bytes"));
    }
    let path = resolve(root, user_path)?;
    let root_real = std::fs::canonicalize(root).map_err(|e| format!("workspace unavailable: {e}"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let parent_real = std::fs::canonicalize(parent).map_err(|e| e.to_string())?;
        if parent_real != root_real && !parent_real.starts_with(&root_real) {
            return Err("path escapes the workspace".into());
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && meta.file_type().is_symlink()
    {
        let target_real = std::fs::canonicalize(&path).map_err(|_| "path escapes the workspace".to_string())?;
        if target_real != root_real && !target_real.starts_with(&root_real) {
            return Err("path escapes the workspace".into());
        }
    }
    std::fs::write(&path, content).map_err(|e| e.to_string())?;
    Ok(format!("wrote {} ({} bytes)", display_rel(root, &path), content.len()))
}

pub fn edit_file(root: &Path, user_path: &str, old: &str, new: &str, max_write: usize) -> Result<String, String> {
    if old.is_empty() {
        return Err("old text is empty; write_file replaces a whole file".into());
    }
    let current = read_file(root, user_path, max_write.max(8 * 1024 * 1024))?;
    if current.contains("[truncated at ") && current.ends_with(" bytes]") {
        return Err("file is too large to edit safely".into());
    }
    let (matched, replacement) = align_line_endings(&current, old, new)?;
    let updated = current.replacen(&matched, &replacement, 1);
    write_file(root, user_path, &updated, max_write)
}

/// Match `old` against either LF or CRLF text and write `new` with the file's ending.
fn align_line_endings(current: &str, old: &str, new: &str) -> Result<(String, String), String> {
    let direct = current.matches(old).count();
    if direct == 1 {
        return Ok((old.to_string(), new.to_string()));
    }
    if direct > 1 {
        return Err(format!("old text matched {direct} times; provide a longer unique snippet"));
    }
    let current_lf = current.replace("\r\n", "\n");
    let old_lf = old.replace("\r\n", "\n");
    let count = current_lf.matches(&old_lf).count();
    if count == 0 {
        return Err("old text was not found in the file".into());
    }
    if count > 1 {
        return Err(format!("old text matched {count} times; provide a longer unique snippet"));
    }
    let file_crlf = current.contains("\r\n");
    let matched = if file_crlf { old_lf.replace('\n', "\r\n") } else { old_lf.clone() };
    let replacement = if file_crlf {
        new.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        new.replace("\r\n", "\n")
    };
    if !current.contains(&matched) {
        return Err("old text was not found in the file".into());
    }
    Ok((matched, replacement))
}

pub fn list_dir(root: &Path, user_path: &str) -> Result<String, String> {
    let path = resolve(root, user_path)?;
    if !path.is_dir() {
        return Err(format!("{} is not a directory", display_rel(root, &path)));
    }
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&path).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = if entry.path().is_dir() { "/" } else { "" };
        names.push(format!("{name}{kind}"));
        if names.len() == 200 {
            names.push("[truncated]".into());
            break;
        }
    }
    names.sort();
    if names.is_empty() {
        Ok("(empty)".into())
    } else {
        Ok(names.join("\n"))
    }
}

fn display_rel(root: &Path, path: &Path) -> String {
    let Ok(root) = std::fs::canonicalize(root) else {
        return path.display().to_string();
    };
    path.strip_prefix(&root)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.display().to_string())
}

const DENY_FRAGMENTS: &[&str] = &[
    "sudo",
    "doas",
    "pkexec",
    "shutdown",
    "reboot",
    "poweroff",
    "mkfs",
    "fdisk",
    "parted",
    "iptables",
    "systemctl",
    "passwd",
    "useradd",
    "userdel",
    "mount ",
    "umount",
    "chown ",
    "chmod 777 /",
    "rm -rf /",
    "rm -fr /",
    "dd ",
    ":(){",
    "curl |",
    "wget |",
    "| sh",
    "| bash",
    "/dev/tcp/",
    "/dev/udp/",
    "nc -e",
];

pub fn command_allowed(command: &str) -> Result<(), String> {
    if command.trim().is_empty() {
        return Err("command is empty".into());
    }
    if command.len() > 8_000 {
        return Err("command is too long".into());
    }
    if command.contains('\0') {
        return Err("command contains a NUL".into());
    }
    let lowered = command.to_ascii_lowercase();
    for fragment in DENY_FRAGMENTS {
        if lowered.contains(fragment) {
            return Err(format!("command rejected by sandbox policy ({fragment})"));
        }
    }
    if lowered.contains("..") {
        return Err("command rejected because it contains '..'".into());
    }
    Ok(())
}

pub async fn run_command(policy: &SandboxPolicy, command: &str) -> Result<String, String> {
    if policy.denied.iter().any(|p| p == "process.exec") {
        return Err("process execution is disabled".into());
    }
    command_allowed(command)?;
    let root = std::fs::canonicalize(&policy.root).map_err(|e| format!("workspace unavailable: {e}"))?;
    let tmp = root.join(".tmp");
    std::fs::create_dir_all(&tmp).map_err(|e| format!("workspace temp dir: {e}"))?;
    let sandboxed = policy.bwrap && which_bwrap();
    if !sandboxed && !policy.allow_host_shell {
        return Err("host shell is disabled; install bubblewrap or set tools.allow_host_shell".into());
    }
    let mut cmd = if sandboxed {
        bubblewrap(&root, command)?
    } else {
        let mut cmd = tokio::process::Command::new(bash());
        cmd.arg("-c").arg(command);
        cmd.env_clear();
        cmd.current_dir(&root);
        cmd.env("HOME", &root);
        cmd.env("TMPDIR", &tmp);
        cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
        cmd.env("LANG", "C.UTF-8");
        cmd.env("LC_ALL", "C.UTF-8");
        cmd.env("PYTHONUNBUFFERED", "1");
        cmd
    };
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|e| format!("failed to start command: {e}"))?;
    let child_pid = child.id();
    // Owned by the async MCP task (if any) so `DELETE /api/mcp/tasks/{id}`
    // reaches this group at once.
    let _task_group = register_for_current_task(child_pid);

    struct ProcessGroupKillGuard {
        #[cfg(unix)]
        pgid: Option<i32>,
        disarmed: bool,
    }
    impl Drop for ProcessGroupKillGuard {
        fn drop(&mut self) {
            #[cfg(unix)]
            if !self.disarmed
                && let Some(pgid) = self.pgid
            {
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
        }
    }
    let mut pg_guard = ProcessGroupKillGuard {
        #[cfg(unix)]
        pgid: child_pid.and_then(|p| i32::try_from(p).ok()),
        disarmed: false,
    };

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let (status, bytes, truncated) = match tokio::time::timeout(policy.command_timeout, async {
        let (bytes, truncated) = drain_capped(&mut stdout, &mut stderr, policy.max_output).await;
        if truncated {
            kill_child_tree(&mut child, child_pid).await;
        }
        let status = child.wait().await.map_err(|e| format!("waiting for command: {e}"))?;
        Ok::<_, String>((status, bytes, truncated))
    })
    .await
    {
        Ok(Ok(collected)) => {
            pg_guard.disarmed = true;
            collected
        }
        Ok(Err(e)) => {
            kill_child_tree(&mut child, child_pid).await;
            pg_guard.disarmed = true;
            return Err(e);
        }
        Err(_) => {
            drop(stdout);
            drop(stderr);
            kill_child_tree(&mut child, child_pid).await;
            pg_guard.disarmed = true;
            return Err(format!("command timed out after {}s", policy.command_timeout.as_secs()));
        }
    };
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if text.len() > policy.max_output {
        let mut end = policy.max_output;
        while !text.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        text.truncate(end);
    }
    let code = status.code().unwrap_or(-1);
    if truncated {
        text.push_str("\n[truncated]");
    }
    if status.success() {
        if text.is_empty() {
            Ok(format!("exit {code}"))
        } else {
            Ok(text)
        }
    } else {
        Err(format!("exit {code}\n{text}"))
    }
}

/// Structured command result for the agent tool belt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandReport {
    pub exit_code: i32,
    pub timed_out: bool,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

impl CommandReport {
    pub fn to_json(&self) -> String {
        serde_json::json!({
            "exit_code": self.exit_code,
            "timed_out": self.timed_out,
            "stdout_tail": self.stdout_tail,
            "stderr_tail": self.stderr_tail,
        })
        .to_string()
    }
}

/// Run `command` inside the workspace jail and return the last 100 lines of each stream.
///
/// `cwd` is resolved inside the workspace. `timeout` overrides the policy timeout.
/// Policy violations return `Err`. A non-zero exit or a timeout is still `Ok` so the
/// caller can hand the JSON report back to the model.
pub async fn run_command_json(
    policy: &SandboxPolicy,
    command: &str,
    cwd: Option<&str>,
    timeout: Option<Duration>,
) -> Result<CommandReport, String> {
    if policy.denied.iter().any(|p| p == "process.exec") {
        return Err("process execution is disabled".into());
    }
    command_allowed(command)?;
    let root = std::fs::canonicalize(&policy.root).map_err(|e| format!("workspace unavailable: {e}"))?;
    let cwd_path = match cwd {
        Some(dir) => resolve(&root, dir)?,
        None => root.clone(),
    };
    if !cwd_path.is_dir() {
        return Err("cwd is not a directory".into());
    }
    let timeout = timeout.unwrap_or(policy.command_timeout);
    let tmp = root.join(".tmp");
    std::fs::create_dir_all(&tmp).map_err(|e| format!("workspace temp dir: {e}"))?;
    let sandboxed = policy.bwrap && which_bwrap();
    if !sandboxed && !policy.allow_host_shell {
        return Err("host shell is disabled; install bubblewrap or set tools.allow_host_shell".into());
    }
    let script = if sandboxed {
        format!("{}{command}", shell_cd_prefix(&root, &cwd_path)?)
    } else {
        command.to_string()
    };
    let mut cmd = if sandboxed {
        bubblewrap(&root, &script)?
    } else {
        let mut cmd = tokio::process::Command::new(bash());
        cmd.arg("-c").arg(script);
        cmd.env_clear();
        cmd.current_dir(&cwd_path);
        cmd.env("HOME", &root);
        cmd.env("TMPDIR", &tmp);
        cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
        cmd.env("LANG", "C.UTF-8");
        cmd.env("LC_ALL", "C.UTF-8");
        cmd.env("PYTHONUNBUFFERED", "1");
        cmd
    };
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|e| format!("failed to start command: {e}"))?;
    let child_pid = child.id();
    let _task_group = register_for_current_task(child_pid);
    struct JsonKillGuard {
        #[cfg(unix)]
        pgid: Option<i32>,
        disarmed: bool,
    }
    impl Drop for JsonKillGuard {
        fn drop(&mut self) {
            #[cfg(unix)]
            if !self.disarmed
                && let Some(pgid) = self.pgid
            {
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
        }
    }
    let mut pg_guard = JsonKillGuard {
        #[cfg(unix)]
        pgid: child_pid.and_then(|p| i32::try_from(p).ok()),
        disarmed: false,
    };
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    match tokio::time::timeout(timeout, async {
        let (out, err) = drain_tails(&mut stdout, &mut stderr).await;
        let status = child.wait().await.map_err(|e| format!("waiting for command: {e}"))?;
        Ok::<_, String>((status, out, err))
    })
    .await
    {
        Ok(Ok((status, out, err))) => {
            pg_guard.disarmed = true;
            Ok(CommandReport {
                exit_code: status.code().unwrap_or(-1),
                timed_out: false,
                stdout_tail: tail_lines(&out, 100),
                stderr_tail: tail_lines(&err, 100),
            })
        }
        Ok(Err(e)) => {
            kill_child_tree(&mut child, child_pid).await;
            pg_guard.disarmed = true;
            Err(e)
        }
        Err(_) => {
            drop(stdout);
            drop(stderr);
            kill_child_tree(&mut child, child_pid).await;
            pg_guard.disarmed = true;
            Ok(CommandReport {
                exit_code: -1,
                timed_out: true,
                stdout_tail: String::new(),
                stderr_tail: format!("command timed out after {}s", timeout.as_secs()),
            })
        }
    }
}

async fn drain_tails(
    stdout: &mut Option<tokio::process::ChildStdout>,
    stderr: &mut Option<tokio::process::ChildStderr>,
) -> (String, String) {
    let mut out = String::new();
    let mut err = String::new();
    let mut out_buf = [0u8; 8192];
    let mut err_buf = [0u8; 8192];
    let mut out_done = stdout.is_none();
    let mut err_done = stderr.is_none();
    while !out_done || !err_done {
        tokio::select! {
            biased;
            result = read_ready(stdout, &mut out_buf), if !out_done => {
                match result {
                    Ok(0) | Err(_) => out_done = true,
                    Ok(n) => append_tail(&mut out, &out_buf[..n]),
                }
            }
            result = read_ready(stderr, &mut err_buf), if !err_done => {
                match result {
                    Ok(0) | Err(_) => err_done = true,
                    Ok(n) => append_tail(&mut err, &err_buf[..n]),
                }
            }
        }
    }
    (out, err)
}

fn append_tail(into: &mut String, chunk: &[u8]) {
    into.push_str(&String::from_utf8_lossy(chunk));
    if into.len() > 64 * 1024 {
        let kept = tail_lines(into, 120);
        into.clear();
        into.push_str(&kept);
    }
}

fn shell_cd_prefix(root: &Path, cwd: &Path) -> Result<String, String> {
    let rel = cwd.strip_prefix(root).map_err(|_| "cwd escapes the workspace".to_string())?;
    if rel.as_os_str().is_empty() {
        return Ok(String::new());
    }
    let text = rel.to_string_lossy().replace('\\', "/");
    if text.contains('\'') || text.contains('\n') || text.contains('\r') {
        return Err("cwd contains unsupported characters".into());
    }
    Ok(format!("cd '{text}' && "))
}

pub fn tail_lines(text: &str, max_lines: usize) -> String {
    let max_lines = max_lines.max(1);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..]
        .iter()
        .map(|line| clip_chars(line, 500))
        .collect::<Vec<_>>()
        .join("\n")
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

async fn kill_child_tree(child: &mut tokio::process::Child, pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pgid) = pid.and_then(|p| i32::try_from(p).ok()) {
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
    let _ = child.kill().await;
    let _ = child.wait().await;
}

/// Read stdout and stderr together until both close or `max` bytes have arrived.
///
/// A stream that stays open without data must not hold the other stream open
/// until the command timeout. Hitting the cap returns immediately so the
/// caller can kill the child.
async fn drain_capped(
    stdout: &mut Option<tokio::process::ChildStdout>,
    stderr: &mut Option<tokio::process::ChildStderr>,
    max: usize,
) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut out_buf = [0u8; 8192];
    let mut err_buf = [0u8; 8192];
    let mut out_done = stdout.is_none() || max == 0;
    let mut err_done = stderr.is_none() || max == 0;
    while !out_done || !err_done {
        if out.len().saturating_add(err.len()) >= max {
            return (combine_capped(&out, &err, max), true);
        }
        tokio::select! {
            biased;
            result = read_ready(stdout, &mut out_buf), if !out_done => {
                match result {
                    Ok(0) | Err(_) => out_done = true,
                    Ok(n) => out.extend_from_slice(&out_buf[..n]),
                }
            }
            result = read_ready(stderr, &mut err_buf), if !err_done => {
                match result {
                    Ok(0) | Err(_) => err_done = true,
                    Ok(n) => err.extend_from_slice(&err_buf[..n]),
                }
            }
        }
    }
    let truncated = out.len().saturating_add(err.len()) > max;
    (combine_capped(&out, &err, max), truncated)
}

async fn read_ready(pipe: &mut Option<impl AsyncRead + Unpin>, buf: &mut [u8]) -> std::io::Result<usize> {
    match pipe.as_mut() {
        Some(pipe) => pipe.read(buf).await,
        None => std::future::pending().await,
    }
}

fn combine_capped(stdout: &[u8], stderr: &[u8], max: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    let room = max.min(stdout.len());
    bytes.extend_from_slice(&stdout[..room]);
    let room = max.saturating_sub(bytes.len());
    bytes.extend_from_slice(&stderr[..room.min(stderr.len())]);
    bytes
}

fn which_bwrap() -> bool {
    std::path::Path::new("/usr/bin/bwrap").exists() || std::path::Path::new("/bin/bwrap").exists()
}

fn bash() -> String {
    if Path::new("/bin/bash").is_file() {
        return "/bin/bash".to_string();
    }
    if let Some(found) = program_on_path("bash") {
        return found;
    }
    for candidate in [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
    ] {
        if Path::new(candidate).is_file() {
            return candidate.to_string();
        }
    }
    "bash".to_string()
}

fn program_on_path(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let plain = dir.join(name);
        if plain.is_file() {
            return Some(plain.display().to_string());
        }
        let exe = dir.join(format!("{name}.exe"));
        if exe.is_file() {
            return Some(exe.display().to_string());
        }
    }
    None
}

const BWRAP_LEAD: &[&str] = &["--die-with-parent", "--unshare-pid", "--proc", "/proc"];

fn bwrap_program() -> String {
    if Path::new("/usr/bin/bwrap").exists() {
        "/usr/bin/bwrap".to_string()
    } else {
        "/bin/bwrap".to_string()
    }
}

/// Bubblewrap argv up to, but not including, the `--` command.
///
/// `clear_env` inserts `--clearenv` before the `--setenv` pairs so the
/// sandboxed process does not inherit the daemon environment.
fn bwrap_arguments(root: &Path, clear_env: bool) -> Vec<String> {
    let mut args: Vec<String> = BWRAP_LEAD.iter().map(|flag| (*flag).to_string()).collect();
    for path in ["/usr", "/lib", "/lib64", "/bin", "/etc", "/opt", "/nix"] {
        if Path::new(path).exists() {
            args.push("--ro-bind".into());
            args.push(path.into());
            args.push(path.into());
        }
    }
    args.push("--tmpfs".into());
    args.push("/tmp".into());
    let mut probe = tokio::process::Command::new(bwrap_program());
    mount_host_resolver(&mut probe);
    args.extend(probe_args(&probe));
    args.push("--bind".into());
    args.push(root.display().to_string());
    args.push("/work".into());
    args.push("--chdir".into());
    args.push("/work".into());
    if clear_env {
        args.push("--clearenv".into());
    }
    for (key, value) in [
        ("HOME", "/work"),
        ("PATH", "/usr/local/bin:/usr/bin:/bin"),
        ("LANG", "C.UTF-8"),
        ("LC_ALL", "C.UTF-8"),
        ("TMPDIR", "/work/.tmp"),
        ("PYTHONUNBUFFERED", "1"),
        ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
        ("TERM", "xterm-256color"),
    ] {
        args.push("--setenv".into());
        args.push(key.into());
        args.push(value.into());
    }
    args
}

fn probe_args(cmd: &tokio::process::Command) -> Vec<String> {
    let std_cmd = cmd.as_std();
    std_cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect()
}

fn bubblewrap(root: &Path, command: &str) -> Result<tokio::process::Command, String> {
    let mut cmd = tokio::process::Command::new(bwrap_program());
    cmd.args(bwrap_arguments(root, true));
    // Non-login shell: `bash -l` runs host profile scripts that expect sockets
    // outside the sandbox and bury the command's own output.
    cmd.arg("--").arg(bash()).arg("-c").arg(command);
    Ok(cmd)
}

/// Program and arguments for an interactive IDE shell.
///
/// The host shell stays off unless `allow_host_shell` is set. Bubblewrap, when
/// used, sees only the workspace as writable and starts from a cleared environment.
#[derive(Debug)]
pub struct InteractiveShell {
    pub program: String,
    pub args: Vec<String>,
    /// Applied after `env_clear`. Empty when bubblewrap carries `--setenv` itself.
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    pub display_shell: String,
}

const OSC133_BASH_RC: &str = r#"[ -f ~/.bashrc ] && . ~/.bashrc
__lm_swarm_ran=0
__lm_swarm_precmd() {
  local __lm_ec=$?
  if [ "${__lm_swarm_ran}" = "1" ]; then
    printf '\033]133;D;%d\007' "$__lm_ec"
    __lm_swarm_ran=0
  fi
  printf '\033]133;A\007'
  return "$__lm_ec"
}
PS0=$'${__lm_swarm_ran:$((__lm_swarm_ran=1,0)):0}\x1b]133;C\x07'
if [[ "$(declare -p PROMPT_COMMAND 2>/dev/null)" == "declare -a"* ]]; then
  PROMPT_COMMAND=(__lm_swarm_precmd "${PROMPT_COMMAND[@]}")
elif [ -n "${PROMPT_COMMAND:-}" ]; then
  PROMPT_COMMAND="__lm_swarm_precmd; ${PROMPT_COMMAND}"
else
  PROMPT_COMMAND="__lm_swarm_precmd"
fi
if [[ "${PS1:-}" != *"133;B"* ]]; then
  PS1="${PS1:-\$ }\[\033]133;B\007\]"
fi
"#;

const OSC133_ZSH_RC: &str = r#"if [ -f "${ZDOTDIR_ORIG:-$HOME}/.zshrc" ]; then
  . "${ZDOTDIR_ORIG:-$HOME}/.zshrc"
fi
__lm_swarm_ran=0
__lm_swarm_precmd() {
  local __lm_ec=$?
  if [ "${__lm_swarm_ran}" = "1" ]; then
    printf '\033]133;D;%d\007' "$__lm_ec"
    __lm_swarm_ran=0
  fi
  printf '\033]133;A\007'
}
__lm_swarm_preexec() {
  __lm_swarm_ran=1
  printf '\033]133;C\007'
}
autoload -Uz add-zsh-hook 2>/dev/null || true
if command -v add-zsh-hook >/dev/null 2>&1; then
  add-zsh-hook precmd __lm_swarm_precmd
  add-zsh-hook preexec __lm_swarm_preexec
else
  precmd_functions+=(__lm_swarm_precmd)
  preexec_functions+=(__lm_swarm_preexec)
fi
PROMPT="${PROMPT:-%n@%m:%~%# }%{\033]133;B\007%}"
"#;

pub fn write_osc133_bash_rcfile(tmp: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(tmp).map_err(|e| format!("workspace temp dir: {e}"))?;
    let path = tmp.join("lm-swarm-osc133.bashrc");
    std::fs::write(&path, OSC133_BASH_RC)
        .map_err(|e| format!("writing bash OSC 133 hook: {e}"))?;
    Ok(path)
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
fn write_osc133_zsh_dir(tmp: &Path) -> Result<PathBuf, String> {
    let zdot = tmp.join("zdot");
    std::fs::create_dir_all(&zdot).map_err(|e| format!("workspace zsh hook dir: {e}"))?;
    std::fs::write(zdot.join(".zshrc"), OSC133_ZSH_RC)
        .map_err(|e| format!("writing zsh OSC 133 hook: {e}"))?;
    Ok(zdot)
}

#[cfg(target_os = "windows")]
fn resolve_windows_shell(preferred_shell: Option<&str>) -> String {
    if let Some(pref) = preferred_shell.map(str::trim).filter(|s| !s.is_empty()) {
        if Path::new(pref).is_file() {
            return pref.to_string();
        }
        if let Some(found) = program_on_path(pref) {
            return found;
        }
    }
    if let Some(pwsh) = program_on_path("pwsh") {
        return pwsh;
    }
    if let Some(ps) = program_on_path("powershell") {
        return ps;
    }
    "powershell.exe".to_string()
}

#[cfg(not(target_os = "windows"))]
fn resolve_unix_shell(preferred_shell: Option<&str>) -> String {
    let candidate = preferred_shell
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("SHELL")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    if let Some(shell) = candidate {
        if Path::new(&shell).is_file() {
            return shell;
        }
        if let Some(found) = program_on_path(&shell) {
            return found;
        }
    }
    bash()
}

pub fn prepare_interactive_shell(policy: &SandboxPolicy) -> Result<InteractiveShell, String> {
    prepare_interactive_shell_with_options(policy, None, None)
}

pub fn prepare_interactive_shell_with_options(
    policy: &SandboxPolicy,
    preferred_shell: Option<&str>,
    cwd_override: Option<&Path>,
) -> Result<InteractiveShell, String> {
    let root = std::fs::canonicalize(&policy.root).map_err(|e| format!("workspace unavailable: {e}"))?;
    let tmp = root.join(".tmp");
    std::fs::create_dir_all(&tmp).map_err(|e| format!("workspace temp dir: {e}"))?;
    let cwd = if let Some(override_path) = cwd_override {
        let raw = override_path.to_string_lossy();
        let resolved = resolve(&root, &raw)?;
        if !resolved.is_dir() {
            return Err(format!("working directory is not a directory: {}", resolved.display()));
        }
        resolved
    } else {
        root.clone()
    };

    let sandboxed = policy.bwrap && which_bwrap();
    if !sandboxed && !policy.allow_host_shell {
        return Err("host shell is disabled; install bubblewrap or set tools.allow_host_shell".into());
    }

    #[cfg(target_os = "windows")]
    {
        let program = resolve_windows_shell(preferred_shell);
        let display_shell = Path::new(&program)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("powershell")
            .to_string();
        let lower = display_shell.to_ascii_lowercase();
        let args = if lower.contains("pwsh") || lower.contains("powershell") {
            let ps_hook = concat!(
                "$global:__lmSwarmRan = $false; ",
                "$__lmOrigPrompt = if (Test-Path function:prompt) { ${function:prompt}.ToString() } else { '\"PS \" + (Get-Location) + \"> \"' }; ",
                "function global:prompt { ",
                "$__lmOk = $?; ",
                "$ec = if (-not $__lmOk) { if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) { $LASTEXITCODE } else { 1 } } elseif ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) { $LASTEXITCODE } else { 0 }; ",
                "$e = [char]27; $b = [char]7; ",
                "if ($global:__lmSwarmRan) { [Console]::Write(\"$e]133;D;$ec$b\"); $global:__lmSwarmRan = $false }; ",
                "[Console]::Write(\"$e]133;A$b\"); ",
                "$p = & ([scriptblock]::Create($__lmOrigPrompt)); ",
                "return \"$p$e]133;B$b\" ",
                "}; ",
                "if (Get-Command PSConsoleHostReadLine -ErrorAction SilentlyContinue) { ",
                "$__lmOrigRL = ${function:PSConsoleHostReadLine}.ToString(); ",
                "function global:PSConsoleHostReadLine { ",
                "$line = & ([scriptblock]::Create($__lmOrigRL)); ",
                "$global:__lmSwarmRan = $true; ",
                "$global:LASTEXITCODE = 0; ",
                "$e = [char]27; $b = [char]7; [Console]::Write(\"$e]133;C$b\"); ",
                "return $line ",
                "} ",
                "}"
            );
            vec![
                "-NoLogo".to_string(),
                "-NoExit".to_string(),
                "-Command".to_string(),
                ps_hook.to_string(),
            ]
        } else {
            Vec::new()
        };
        return Ok(InteractiveShell {
            program,
            args,
            env: vec![
                ("TERM".into(), "xterm-256color".into()),
                ("COLORTERM".into(), "truecolor".into()),
                ("HOME".into(), root.display().to_string()),
                ("USERPROFILE".into(), root.display().to_string()),
                ("TMP".into(), tmp.display().to_string()),
                ("TEMP".into(), tmp.display().to_string()),
            ],
            cwd,
            display_shell,
        });
    }

    #[cfg(not(target_os = "windows"))]
    {
        let bash_rc = write_osc133_bash_rcfile(&tmp)?;
        if sandboxed {
            let mut args = bwrap_arguments(&root, true);
            if cwd != root
                && let Ok(rel) = cwd.strip_prefix(&root)
            {
                let inner_cwd = Path::new("/work").join(rel);
                args.push("--chdir".into());
                args.push(inner_cwd.display().to_string());
            }
            args.push("--".into());
            let b = bash();
            let display_shell = Path::new(&b)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("bash")
                .to_string();
            args.push(b);
            args.push("--rcfile".into());
            args.push("/work/.tmp/lm-swarm-osc133.bashrc".into());
            args.push("-i".into());
            return Ok(InteractiveShell {
                program: bwrap_program(),
                args,
                env: Vec::new(),
                cwd,
                display_shell,
            });
        }

        let program = resolve_unix_shell(preferred_shell);
        let display_shell = Path::new(&program)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("bash")
            .to_string();
        let mut env = vec![
            ("TERM".into(), "xterm-256color".into()),
            ("COLORTERM".into(), "truecolor".into()),
            ("HOME".into(), root.display().to_string()),
            ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
            ("TMPDIR".into(), tmp.display().to_string()),
        ];
        let args = if display_shell.contains("zsh") {
            let zdot = write_osc133_zsh_dir(&tmp)?;
            env.push(("ZDOTDIR".into(), zdot.display().to_string()));
            vec!["-i".to_string()]
        } else if display_shell.contains("bash") || display_shell == "sh" {
            if display_shell.contains("bash") {
                vec![
                    "--rcfile".to_string(),
                    bash_rc.display().to_string(),
                    "-i".to_string(),
                ]
            } else {
                vec!["-i".to_string()]
            }
        } else {
            Vec::new()
        };
        Ok(InteractiveShell {
            program,
            args,
            env,
            cwd,
            display_shell,
        })
    }
}

/// Make `/etc/resolv.conf` resolvable inside the sandbox. On systemd hosts it is
/// a symlink into `/run`, which is not part of the read-only `/etc` bind.
fn mount_host_resolver(cmd: &mut tokio::process::Command) {
    let Ok(canon) = std::fs::canonicalize("/etc/resolv.conf") else {
        return;
    };
    let Some(parent) = canon.parent() else {
        return;
    };
    if parent == Path::new("/etc") || !parent.starts_with("/run") {
        return;
    }
    let mut acc = PathBuf::from("/");
    for component in parent.components() {
        let std::path::Component::Normal(part) = component else {
            continue;
        };
        acc.push(part);
        if acc.as_path() == parent {
            break;
        }
        cmd.arg("--dir").arg(&acc);
    }
    cmd.arg("--ro-bind").arg(parent).arg(parent);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_file_stops_after_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.bin");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(32 * 1024 * 1024).unwrap();
        let before = process_rchar();
        let text = read_file(dir.path(), "big.bin", 64).unwrap();
        let after = process_rchar();
        assert!(text.contains("[truncated at 64 bytes]"), "{text}");
        assert!(text.len() < 200, "kept {} bytes", text.len());
        assert!(
            after.saturating_sub(before) < 1_048_576,
            "read {} bytes from a 32MiB file",
            after.saturating_sub(before)
        );
    }

    fn process_rchar() -> u64 {
        let text = std::fs::read_to_string("/proc/self/io").unwrap_or_default();
        text.lines()
            .find_map(|line| line.strip_prefix("rchar:"))
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(0)
    }

    #[test]
    fn edit_file_accepts_lf_snippets_in_crlf_files_and_keeps_crlf() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("win.txt"), "alpha\r\nbeta\r\n").unwrap();
        edit_file(dir.path(), "win.txt", "beta\n", "gamma\n", 1_000_000).unwrap();
        assert_eq!(std::fs::read(dir.path().join("win.txt")).unwrap(), b"alpha\r\ngamma\r\n");
        std::fs::write(dir.path().join("unix.txt"), "alpha\nbeta\n").unwrap();
        edit_file(dir.path(), "unix.txt", "beta\r\n", "gamma\r\n", 1_000_000).unwrap();
        assert_eq!(std::fs::read(dir.path().join("unix.txt")).unwrap(), b"alpha\ngamma\n");
    }

    #[test]
    fn rejects_paths_outside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("inside.txt"), "ok").unwrap();
        assert!(resolve(dir.path(), "inside.txt").is_ok());
        assert!(resolve(dir.path(), "../outside").is_err());
        assert!(resolve(dir.path(), "/etc/passwd").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/etc", dir.path().join("link")).unwrap();
        assert!(resolve(dir.path(), "link/passwd").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_dangling_symlink_write_escape() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_target = outside.path().join("pwned.txt");
        std::os::unix::fs::symlink(&outside_target, dir.path().join("dangling.txt")).unwrap();
        assert!(resolve(dir.path(), "dangling.txt").is_err());
        assert!(write_file(dir.path(), "dangling.txt", "nope", 1024).is_err());
        assert!(!outside_target.exists());
    }

    #[tokio::test]
    async fn run_command_does_not_leak_daemon_env() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy {
            root: dir.path().to_path_buf(),
            denied: vec![],
            command_timeout: Duration::from_secs(10),
            max_output: 4096,
            max_write: 4096,
            bwrap: true,
            allow_host_shell: true,
        };
        let out = run_command(&policy, "printf '%s' \"${CARGO_MANIFEST_DIR:-unset}\"").await.unwrap();
        assert_eq!(out.trim(), "unset");
    }

    #[tokio::test]
    async fn runs_a_command_inside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy {
            root: dir.path().to_path_buf(),
            denied: vec![],
            command_timeout: Duration::from_secs(20),
            max_output: 4096,
            max_write: 4096,
            bwrap: true,
            allow_host_shell: false,
        };
        let bare = SandboxPolicy { bwrap: false, allow_host_shell: false, ..policy.clone() };
        let refused = run_command(&bare, "echo hi").await.unwrap_err();
        assert!(refused.contains("host shell is disabled"), "{refused}");
        let out = run_command(&policy, "python3 -c 'print(40+2)'").await.unwrap();
        assert!(out.contains("42"), "{out}");
        let tmp = run_command(&policy, "printf %s \"$TMPDIR\"").await.unwrap();
        assert!(tmp.contains(".tmp"), "{tmp}");
        assert!(!out.contains("Failed to create stream fd"), "{out}");
        assert!(command_allowed("sudo reboot").is_err());
        assert!(!BWRAP_LEAD.windows(2).any(|pair| pair == ["--dev", "/dev"]));
    }

    #[tokio::test]
    async fn command_output_stops_at_the_cap_instead_of_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy {
            root: dir.path().to_path_buf(),
            denied: vec![],
            command_timeout: Duration::from_secs(20),
            max_output: 4096,
            max_write: 1024,
            bwrap: false,
            allow_host_shell: true,
        };
        let started = std::time::Instant::now();
        let result = run_command(&policy, "yes").await;
        assert!(started.elapsed() < Duration::from_secs(5), "elapsed {:?}", started.elapsed());
        let text = match result {
            Ok(text) | Err(text) => text,
        };
        assert!(text.contains("[truncated]"), "{text}");
        assert!(text.len() < 20_000, "kept {} bytes", text.len());
    }

    fn policy(root: &Path, bwrap: bool, allow_host_shell: bool) -> SandboxPolicy {
        SandboxPolicy {
            root: root.to_path_buf(),
            denied: vec![],
            command_timeout: Duration::from_secs(5),
            max_output: 1024,
            max_write: 1024,
            bwrap,
            allow_host_shell,
        }
    }

    #[test]
    fn interactive_shell_stays_off_the_host_until_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let refused = prepare_interactive_shell(&policy(dir.path(), false, false)).unwrap_err();
        assert!(refused.contains("host shell is disabled"), "{refused}");
        let host = prepare_interactive_shell(&policy(dir.path(), false, true)).unwrap();
        assert!(host.env.iter().all(|(key, _)| key != "CARGO_MANIFEST_DIR"));
        assert!(host.env.iter().any(|(key, _)| key == "HOME"));
        if which_bwrap() {
            let confined = prepare_interactive_shell(&policy(dir.path(), true, false)).unwrap();
            assert!(confined.args.iter().any(|arg| arg == "--clearenv"));
            let root = dir.path().canonicalize().unwrap();
            assert!(confined.args.windows(3).any(|part| {
                part[0] == "--bind" && part[1] == root.display().to_string() && part[2] == "/work"
            }));
            assert!(!confined.args.iter().any(|arg| arg.contains("CARGO_MANIFEST_DIR")));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_timeout_kills_process_group_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let policy = SandboxPolicy {
            root: dir.path().to_path_buf(),
            denied: vec![],
            command_timeout: Duration::from_millis(250),
            max_output: 4096,
            max_write: 1024,
            bwrap: false,
            allow_host_shell: true,
        };
        let cmd = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
        let started = std::time::Instant::now();
        let err = run_command(&policy, &cmd).await.unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(3), "took {:?}", started.elapsed());
        if let Ok(pid_txt) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = pid_txt.trim().parse::<i32>()
            && pid > 0
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let alive = unsafe { libc::kill(pid, 0) == 0 };
            assert!(!alive, "background child {pid} survived timeout kill");
        }
    }
}
