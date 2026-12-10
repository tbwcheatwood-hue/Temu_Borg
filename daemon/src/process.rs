//! Cross-platform process-tree lifecycle helpers.
//!
//! Long-running children (MCP stdio servers, `rpc-server`, `llama-server`) are
//! spawned into their own process group so a teardown reaches grandchildren
//! that the child forked. Unix uses `killpg`; Windows uses `taskkill /T`, which
//! walks the same tree.
//!
//! Every helper degrades to a plain child kill when the platform call fails, so
//! a teardown never panics.

use std::process::{Child, Command};

/// Put the child in its own process group (Unix) so a group signal reaches it
/// and every process it forks. On Windows this only hides the console window;
/// tree teardown goes through [`terminate_tree`].
pub fn detach_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

/// Ask a process group to stop. Returns `true` when the platform call reported
/// success. Unix sends `SIGTERM` to the group; Windows runs `taskkill /T` without
/// `/F` so the child can flush.
pub fn request_terminate(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: `pid` is a live child pid that was spawned into its own group.
        unsafe { libc::killpg(pid as libc::pid_t, libc::SIGTERM) == 0 }
    }
    #[cfg(windows)]
    {
        std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

/// Force a process group to stop. Unix sends `SIGKILL` to the group; Windows
/// runs `taskkill /T /F`.
pub fn force_terminate(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: same contract as `request_terminate`.
        unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) == 0 }
    }
    #[cfg(windows)]
    {
        std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

/// Stop a child and its whole tree: polite signal first, forced after the
/// grace period. The child is always reaped, so no zombie stays behind.
pub async fn terminate_tree(child: &mut Child, grace: std::time::Duration) {
    let pid = child.id();
    if request_terminate(pid) {
        let deadline = tokio::time::Instant::now() + grace;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                _ => break,
            }
        }
    }
    let _ = force_terminate(pid);
    let _ = child.kill();
    let _ = child.wait();
}

/// Blocking variant for `Drop` paths and synchronous shutdown code.
pub fn terminate_tree_blocking(child: &mut Child, grace: std::time::Duration) {
    let pid = child.id();
    if request_terminate(pid) {
        let deadline = std::time::Instant::now() + grace;
        while std::time::Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
                Err(_) => break,
            }
        }
    }
    let _ = force_terminate(pid);
    let _ = child.kill();
    let _ = child.wait();
}

/// Pick the address a worker-side `rpc-server` binds to. A tailnet or LAN IP is
/// always preferred over a wildcard bind; the wildcard is refused outright
/// because an unguarded RPC endpoint accepts work from any network the host can
/// reach.
pub fn rpc_bind_address(preferred: Option<&str>, fallback: Option<&str>) -> Option<String> {
    let is_wildcard = |addr: &str| {
        let host = addr
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(addr)
            .trim_matches(|c| c == '[' || c == ']')
            .trim_end_matches(':');
        matches!(host, "0.0.0.0" | "::" | "*" | "")
    };
    [preferred, fallback]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|addr| !addr.is_empty() && !is_wildcard(addr))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_bind_never_returns_a_wildcard() {
        assert_eq!(
            rpc_bind_address(Some("100.64.0.7"), Some("192.168.1.9")),
            Some("100.64.0.7".to_string())
        );
        assert_eq!(
            rpc_bind_address(Some("0.0.0.0:50052"), Some("192.168.1.9")),
            Some("192.168.1.9".to_string())
        );
        assert_eq!(
            rpc_bind_address(Some("[::]:50052"), Some("100.64.0.7")),
            Some("100.64.0.7".to_string())
        );
        assert_eq!(rpc_bind_address(Some("0.0.0.0"), Some("::")), None);
        assert_eq!(rpc_bind_address(None, None), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminate_tree_kills_a_spawned_child() {
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        detach_process_group(&mut cmd);
        let mut child = cmd.spawn().expect("spawning sleep");
        let pid = child.id();
        assert!(pid > 0);
        terminate_tree(&mut child, std::time::Duration::from_millis(200)).await;
        assert!(child.try_wait().expect("waiting child").is_some());
    }
}
