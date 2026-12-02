//! Workspace jail for file tools and a bounded command runner.
//!
//! File paths have to stay inside the workspace, including paths that go
//! through a symlink. Commands run with a timeout, an output cap, and a
//! denylist. Bubblewrap is used when it is installed so the command's view
//! of the filesystem is the workspace plus a read-only system.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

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
        if cursor == root || cursor.exists() {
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
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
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
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let parent_real = std::fs::canonicalize(parent).map_err(|e| e.to_string())?;
        let root_real = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
        if parent_real != root_real && !parent_real.starts_with(&root_real) {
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
    let count = current.matches(old).count();
    if count == 0 {
        return Err("old text was not found in the file".into());
    }
    if count > 1 {
        return Err(format!("old text matched {count} times; provide a longer unique snippet"));
    }
    let updated = current.replacen(old, new, 1);
    write_file(root, user_path, &updated, max_write)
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
        cmd.current_dir(&root);
        cmd.env("HOME", &root);
        cmd.env("TMPDIR", &tmp);
        cmd.env("PYTHONUNBUFFERED", "1");
        cmd
    };
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    let collected = tokio::time::timeout(policy.command_timeout, cmd.output()).await;
    let output = match collected {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => return Err(format!("failed to start command: {e}")),
        Err(_) => return Err(format!("command timed out after {}s", policy.command_timeout.as_secs())),
    };
    let mut text = String::new();
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    if !output.stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    let truncated = if text.len() > policy.max_output {
        let mut end = policy.max_output;
        while !text.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        text.truncate(end);
        true
    } else {
        false
    };
    let code = output.status.code().unwrap_or(-1);
    if truncated {
        text.push_str("\n[truncated]");
    }
    if output.status.success() {
        if text.is_empty() {
            Ok(format!("exit {code}"))
        } else {
            Ok(text)
        }
    } else {
        Err(format!("exit {code}\n{text}"))
    }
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

fn bubblewrap(root: &Path, command: &str) -> Result<tokio::process::Command, String> {
    let bwrap = if Path::new("/usr/bin/bwrap").exists() {
        "/usr/bin/bwrap"
    } else {
        "/bin/bwrap"
    };
    let mut cmd = tokio::process::Command::new(bwrap);
    for flag in BWRAP_LEAD {
        cmd.arg(flag);
    }
    for path in ["/usr", "/lib", "/lib64", "/bin", "/etc", "/opt", "/nix"] {
        if Path::new(path).exists() {
            cmd.arg("--ro-bind").arg(path).arg(path);
        }
    }
    cmd.arg("--tmpfs").arg("/tmp");
    mount_host_resolver(&mut cmd);
    cmd.arg("--bind").arg(root).arg("/work");
    cmd.arg("--chdir").arg("/work");
    cmd.arg("--setenv").arg("HOME").arg("/work");
    cmd.arg("--setenv").arg("PATH").arg("/usr/local/bin:/usr/bin:/bin");
    cmd.arg("--setenv").arg("LANG").arg("C.UTF-8");
    cmd.arg("--setenv").arg("LC_ALL").arg("C.UTF-8");
    cmd.arg("--setenv").arg("TMPDIR").arg("/work/.tmp");
    cmd.arg("--setenv").arg("PYTHONUNBUFFERED").arg("1");
    cmd.arg("--setenv").arg("PIP_DISABLE_PIP_VERSION_CHECK").arg("1");
    // Non-login shell: `bash -l` runs host profile scripts that expect sockets
    // outside the sandbox and bury the command's own output.
    cmd.arg("--").arg(bash()).arg("-c").arg(command);
    Ok(cmd)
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
    fn rejects_paths_outside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("inside.txt"), "ok").unwrap();
        assert!(resolve(dir.path(), "inside.txt").is_ok());
        assert!(resolve(dir.path(), "../outside").is_err());
        assert!(resolve(dir.path(), "/etc/passwd").is_err());
    }

    #[test]
    fn rejects_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/etc", dir.path().join("link")).unwrap();
        assert!(resolve(dir.path(), "link/passwd").is_err());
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
}
