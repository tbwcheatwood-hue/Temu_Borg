//! Path jail for repo-memory files.
//!
//! `AGENTS.md`, `.temu-borg/memory.md` and `.temu-borg/memory.conflicts.md`
//! must resolve inside the active workspace root. A relative escape (`../`) is
//! rejected lexically, and a symlink whose target leaves the root is rejected
//! after canonicalization, so a linked file cannot redirect a write.

use super::SyncError;
use std::path::{Component, Path, PathBuf};

/// Canonical workspace root, or `SyncError::UnknownWorkspace`.
pub fn canonical_workspace(path: &str) -> Result<PathBuf, SyncError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(SyncError::Invalid {
            detail: "workspace path is empty".into(),
        });
    }
    let root = std::fs::canonicalize(trimmed).map_err(|_| SyncError::UnknownWorkspace {
        path: trimmed.to_string(),
    })?;
    if !root.is_dir() {
        return Err(SyncError::UnknownWorkspace {
            path: trimmed.to_string(),
        });
    }
    Ok(root)
}

/// Resolve `relative` under a canonical `workspace`, never leaving it.
pub fn resolve_inside(workspace: &Path, relative: &str) -> Result<PathBuf, SyncError> {
    if relative
        .chars()
        .any(|c| c == '\0' || c == '\n' || c == '\r')
    {
        return Err(SyncError::Invalid {
            detail: "path contains a control character".into(),
        });
    }
    let rel = Path::new(relative);
    for component in rel.components() {
        match component {
            Component::ParentDir => {
                return Err(SyncError::OutsideWorkspace {
                    path: relative.to_string(),
                    reason: "parent directory segment is not allowed".into(),
                });
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(SyncError::OutsideWorkspace {
                    path: relative.to_string(),
                    reason: "absolute paths are not allowed".into(),
                });
            }
            Component::CurDir | Component::Normal(_) => {}
        }
    }

    let joined = workspace.join(rel);
    let lexical = normalize(&joined);
    if lexical != workspace && !lexical.starts_with(workspace) {
        return Err(SyncError::OutsideWorkspace {
            path: relative.to_string(),
            reason: "path escapes the workspace root".into(),
        });
    }

    // Walk to the deepest existing ancestor so a not-yet-created file can still
    // be checked against a symlinked parent.
    let mut probe = lexical.clone();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::symlink_metadata(&probe) {
            Ok(_) => {
                let real = std::fs::canonicalize(&probe).map_err(|err| SyncError::Io {
                    detail: format!("cannot resolve {}: {err}", probe.display()),
                })?;
                if real != workspace && !real.starts_with(workspace) {
                    return Err(SyncError::OutsideWorkspace {
                        path: relative.to_string(),
                        reason: format!("{} resolves outside the workspace root", probe.display()),
                    });
                }
                let mut out = real;
                for part in missing.iter().rev() {
                    out.push(part);
                }
                if out != workspace && !out.starts_with(workspace) {
                    return Err(SyncError::OutsideWorkspace {
                        path: relative.to_string(),
                        reason: "path escapes the workspace root".into(),
                    });
                }
                return Ok(out);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = probe.file_name().map(|n| n.to_os_string()) else {
                    return Err(SyncError::OutsideWorkspace {
                        path: relative.to_string(),
                        reason: "path escapes the workspace root".into(),
                    });
                };
                missing.push(name);
                if !probe.pop() {
                    return Err(SyncError::OutsideWorkspace {
                        path: relative.to_string(),
                        reason: "path escapes the workspace root".into(),
                    });
                }
            }
            Err(err) => {
                return Err(SyncError::Io {
                    detail: format!("cannot inspect {}: {err}", probe.display()),
                });
            }
        }
    }
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn canonical_workspace_rejects_a_missing_or_file_root() {
        assert!(matches!(
            canonical_workspace("/definitely/not/a/dir/temu-borg"),
            Err(SyncError::UnknownWorkspace { .. })
        ));
        assert!(matches!(
            canonical_workspace("  "),
            Err(SyncError::Invalid { .. })
        ));
    }

    #[test]
    fn canonical_workspace_accepts_a_directory() {
        let dir = TempDir::new().expect("tempdir");
        let root = canonical_workspace(&dir.path().to_string_lossy()).expect("ok");
        assert!(root.is_dir());
    }

    #[test]
    fn relative_paths_stay_inside() {
        let dir = TempDir::new().expect("tempdir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        let resolved = resolve_inside(&root, ".temu-borg/memory.md").expect("inside");
        assert_eq!(resolved, root.join(".temu-borg").join("memory.md"));
        let dot = resolve_inside(&root, "./AGENTS.md").expect("inside");
        assert_eq!(dot, root.join("AGENTS.md"));
    }

    #[test]
    fn parent_segments_and_absolute_paths_are_rejected() {
        let dir = TempDir::new().expect("tempdir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        assert!(matches!(
            resolve_inside(&root, "../outside.md"),
            Err(SyncError::OutsideWorkspace { .. })
        ));
        assert!(matches!(
            resolve_inside(&root, "/etc/passwd"),
            Err(SyncError::OutsideWorkspace { .. })
        ));
        assert!(matches!(
            resolve_inside(&root, "bad\0name.md"),
            Err(SyncError::Invalid { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_rejected() {
        let dir = TempDir::new().expect("tempdir");
        let outside = TempDir::new().expect("outside");
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        std::fs::create_dir_all(root.join(".temu-borg")).expect("dir");
        std::os::unix::fs::symlink(outside.path(), root.join(".temu-borg").join("memory.md"))
            .expect("symlink");

        let err = resolve_inside(&root, ".temu-borg/memory.md").expect_err("must reject");
        assert!(matches!(err, SyncError::OutsideWorkspace { .. }));
        assert_eq!(err.status(), 403);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_that_stays_inside_is_allowed() {
        let dir = TempDir::new().expect("tempdir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        std::fs::create_dir_all(root.join(".temu-borg")).expect("dir");
        std::fs::write(root.join("real.md"), "x").expect("write");
        std::os::unix::fs::symlink(root.join("real.md"), root.join(".temu-borg").join("memory.md"))
            .expect("symlink");
        let resolved = resolve_inside(&root, ".temu-borg/memory.md").expect("inside");
        assert_eq!(resolved, root.join("real.md"));
    }
}
