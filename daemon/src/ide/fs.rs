//! HTTP file API for the IDE file explorer.
//!
//! All paths are jail-checked with the same `sandbox::resolve` used by the
//! agent tool workspace, so the IDE cannot read or write outside the IDE
//! workspace root. Admin key required.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::{delete, get, post, put};
use axum::Router;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::UNIX_EPOCH;
use tokio::fs;

use crate::data::gateway::{api_error, GatewayState};
use crate::tools::sandbox;

/// Router mounted under `/api/fs` with the admin-key middleware applied by
/// the caller.
pub fn router() -> Router<GatewayState> {
    Router::new()
        .route("/list", get(list_dir))
        .route("/stat", get(stat))
        .route("/read", get(read_file))
        .route("/write", put(write_file))
        .route("/mkdir", post(make_dir))
        .route("/delete", delete(remove_path))
        .route("/apply", post(super::patch::apply_patch))
        .route("/revert", post(super::patch::revert_patch))
}

#[derive(Deserialize)]
pub struct FsQuery {
    path: String,
    #[serde(default)]
    recursive: bool,
}

#[derive(Serialize)]
pub struct Entry {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    size: u64,
    modified: Option<String>,
}

#[derive(Serialize)]
pub struct ListResponse {
    path: String,
    entries: Vec<Entry>,
}

#[derive(Serialize)]
pub struct StatResponse {
    path: String,
    exists: bool,
    #[serde(rename = "type")]
    kind: Option<String>,
    size: u64,
    modified: Option<String>,
}

#[derive(Serialize)]
pub struct ReadResponse {
    path: String,
    content: String,
    size: usize,
    truncated: bool,
    sha256: String,
}

#[derive(Deserialize)]
pub struct WriteBody {
    content: String,
}

#[derive(Serialize)]
pub struct OkResponse {
    ok: bool,
    message: String,
}

async fn list_dir(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
) -> impl IntoResponse {
    match list_dir_inner(&state.ide_workspace, &query.path).await {
        Ok(entries) => Json(ListResponse { path: query.path, entries }).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn stat(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
) -> impl IntoResponse {
    match stat_inner(&state.ide_workspace, &query.path).await {
        Ok(stat) => Json(stat).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn read_file(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
) -> impl IntoResponse {
    match read_file_inner(&state.ide_workspace, &query.path).await {
        Ok(resp) => Json(resp).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn write_file(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
    Json(body): Json<WriteBody>,
) -> impl IntoResponse {
    match write_file_inner(&state.ide_workspace, &query.path, &body.content).await {
        Ok(msg) => Json(OkResponse { ok: true, message: msg }).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn make_dir(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
) -> impl IntoResponse {
    match make_dir_inner(&state.ide_workspace, &query.path).await {
        Ok(msg) => Json(OkResponse { ok: true, message: msg }).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn remove_path(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
) -> impl IntoResponse {
    match remove_path_inner(&state.ide_workspace, &query.path, query.recursive).await {
        Ok(msg) => Json(OkResponse { ok: true, message: msg }).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn list_dir_inner(root: &Path, user_path: &str) -> Result<Vec<Entry>, String> {
    let path = sandbox::resolve(root, user_path)?;
    if !path.is_dir() {
        return Err(format!("{user_path} is not a directory"));
    }
    let mut entries = Vec::new();
    let mut read_dir = fs::read_dir(&path).await.map_err(|e| e.to_string())?;
    while let Some(entry) = read_dir.next_entry().await.map_err(|e| e.to_string())? {
        let metadata = entry.metadata().await.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = if metadata.is_dir() {
            "dir"
        } else if metadata.is_symlink() {
            "symlink"
        } else {
            "file"
        };
        let modified = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs().to_string());
        entries.push(Entry {
            name,
            kind: kind.to_string(),
            size: metadata.len(),
            modified,
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

async fn stat_inner(root: &Path, user_path: &str) -> Result<StatResponse, String> {
    let path = match sandbox::resolve(root, user_path) {
        Ok(p) => p,
        Err(_) => {
            return Ok(StatResponse {
                path: user_path.to_string(),
                exists: false,
                kind: None,
                size: 0,
                modified: None,
            });
        }
    };
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Ok(StatResponse {
            path: user_path.to_string(),
            exists: false,
            kind: None,
            size: 0,
            modified: None,
        });
    }
    let metadata = path.metadata().map_err(|e| e.to_string())?;
    let kind = if metadata.is_dir() {
        Some("dir".to_string())
    } else if metadata.is_symlink() {
        Some("symlink".to_string())
    } else {
        Some("file".to_string())
    };
    let modified = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs().to_string());
    Ok(StatResponse {
        path: user_path.to_string(),
        exists: true,
        kind,
        size: metadata.len(),
        modified,
    })
}

async fn read_file_inner(root: &Path, user_path: &str) -> Result<ReadResponse, String> {
    let path = sandbox::resolve(root, user_path)?;
    if !path.is_file() {
        return Err(format!("{user_path} is not a file"));
    }
    let bytes = fs::read(&path).await.map_err(|e| e.to_string())?;
    let size = bytes.len();
    let sha256 = super::patch::sha256_hex(&bytes);
    const MAX: usize = 2_000_000; // 2 MiB cap for the editor path
    let (content, truncated) = if size > MAX {
        let text = String::from_utf8_lossy(&bytes[..MAX]).into_owned();
        (format!("{text}\n[truncated at {MAX} bytes]"), true)
    } else {
        (String::from_utf8_lossy(&bytes).into_owned(), false)
    };
    Ok(ReadResponse { path: user_path.to_string(), content, size, truncated, sha256 })
}

async fn write_file_inner(root: &Path, user_path: &str, content: &str) -> Result<String, String> {
    const MAX_WRITE: usize = 5_000_000; // 5 MiB
    if content.len() > MAX_WRITE {
        return Err(format!("content exceeds {MAX_WRITE} bytes"));
    }
    let path = sandbox::resolve(root, user_path)?;
    place_file(root, &path, user_path, content).await
}

/// Rechecks the parent after creating it. `resolve` can only see the tree
/// that existed when it ran, so a parent swapped for a symlink in between
/// must not receive the write.
async fn place_file(root: &Path, path: &Path, user_path: &str, content: &str) -> Result<String, String> {
    let root_real = fs::canonicalize(root).await.map_err(|e| e.to_string())?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await.map_err(|e| e.to_string())?;
        let parent_real = fs::canonicalize(parent).await.map_err(|e| e.to_string())?;
        if parent_real != root_real && !parent_real.starts_with(&root_real) {
            return Err("path escapes the workspace".into());
        }
    }
    if let Ok(meta) = fs::symlink_metadata(path).await
        && meta.file_type().is_symlink()
    {
        let target_real = fs::canonicalize(path)
            .await
            .map_err(|_| "path escapes the workspace".to_string())?;
        if target_real != root_real && !target_real.starts_with(&root_real) {
            return Err("path escapes the workspace".into());
        }
    }
    fs::write(path, content).await.map_err(|e| e.to_string())?;
    Ok(format!("wrote {} ({} bytes)", user_path, content.len()))
}

async fn make_dir_inner(root: &Path, user_path: &str) -> Result<String, String> {
    let path = sandbox::resolve(root, user_path)?;
    fs::create_dir_all(&path).await.map_err(|e| e.to_string())?;
    Ok(format!("created directory {}", user_path))
}

async fn remove_path_inner(root: &Path, user_path: &str, recursive: bool) -> Result<String, String> {
    let root_real = fs::canonicalize(root).await.map_err(|e| e.to_string())?;
    let path = sandbox::resolve(root, user_path)?;
    if path == root_real {
        return Err("cannot delete workspace root".into());
    }
    let meta = fs::symlink_metadata(&path).await.map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("{user_path} does not exist"),
        _ => e.to_string(),
    })?;
    if recursive {
        remove_dir_all_recursive(&path).await.map_err(|e| e.to_string())?;
        Ok(format!("removed {}", user_path))
    } else {
        if meta.is_dir() {
            let empty = fs::read_dir(&path)
                .await
                .map_err(|e| e.to_string())?
                .next_entry()
                .await
                .map_err(|e| e.to_string())?
                .is_none();
            if !empty {
                return Err(format!("{user_path} is not empty; use recursive=true"));
            }
            fs::remove_dir(&path).await.map_err(|e| e.to_string())?;
        } else {
            fs::remove_file(&path).await.map_err(|e| e.to_string())?;
        }
        Ok(format!("removed {}", user_path))
    }
}

async fn remove_dir_all_recursive(path: &Path) -> Result<(), std::io::Error> {
    let meta = fs::symlink_metadata(path).await?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return fs::remove_file(path).await;
    }
    let mut read_dir = fs::read_dir(path).await?;
    while let Some(entry) = read_dir.next_entry().await? {
        let child = entry.path();
        let child_meta = fs::symlink_metadata(&child).await?;
        if child_meta.file_type().is_dir() && !child_meta.file_type().is_symlink() {
            Box::pin(remove_dir_all_recursive(&child)).await?;
        } else {
            fs::remove_file(&child).await?;
        }
    }
    fs::remove_dir(path).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self as sync_fs};
    use std::io::Write;
    use tempfile::TempDir;

    fn make_root() -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let root = dir.path().to_path_buf();
        sync_fs::create_dir_all(root.join("sub")).unwrap();
        sync_fs::File::create(root.join("hello.txt")).unwrap().write_all(b"hello").unwrap();
        sync_fs::File::create(root.join("sub/nested.txt")).unwrap().write_all(b"nested").unwrap();
        (dir, root)
    }

    #[tokio::test]
    async fn normal_path_within_workspace_lists_and_reads() {
        let (_dir, root) = make_root();
        let entries = list_dir_inner(&root, ".").await.unwrap();
        assert!(entries.iter().any(|e| e.name == "hello.txt"));
        let entries = list_dir_inner(&root, "sub").await.unwrap();
        assert!(entries.iter().any(|e| e.name == "nested.txt"));

        let read = read_file_inner(&root, "hello.txt").await.unwrap();
        assert_eq!(read.content, "hello");

        let stat = stat_inner(&root, "hello.txt").await.unwrap();
        assert!(stat.exists);
        assert_eq!(stat.kind, Some("file".to_string()));
    }

    #[tokio::test]
    async fn dotdot_escape_is_rejected() {
        let (_dir, root) = make_root();
        let root_canon = std::fs::canonicalize(&root).unwrap();
        let outside = root_canon.parent().unwrap().to_path_buf();

        // list_dir
        assert!(list_dir_inner(&root, "../").await.is_err());
        assert!(list_dir_inner(&root, "../../").await.is_err());
        assert!(list_dir_inner(&root, "sub/../../").await.is_err());

        // read_file
        assert!(read_file_inner(&root, "../hello.txt").await.is_err());
        assert!(read_file_inner(&root, "../").await.is_err());

        // stat (resolve error should return exists:false, not crash)
        let stat = stat_inner(&root, "../").await.unwrap();
        assert!(!stat.exists);

        // write_file outside
        assert!(write_file_inner(&root, "../evil.txt", "x").await.is_err());

        // mkdir outside
        assert!(make_dir_inner(&root, "../evil_dir").await.is_err());

        // delete outside
        assert!(remove_path_inner(&root, "../", false).await.is_err());

        // Confirm nothing was written outside
        assert!(!outside.join("evil.txt").exists());
        assert!(!outside.join("evil_dir").exists());
    }

    #[tokio::test]
    async fn absolute_path_outside_workspace_is_rejected() {
        let (_dir, root) = make_root();
        let outside = std::env::temp_dir().join("temu_borg_fs_test_abs_outside");
        sync_fs::create_dir_all(&outside).unwrap();
        sync_fs::File::create(outside.join("secret.txt")).unwrap().write_all(b"secret").unwrap();

        let abs = outside.to_string_lossy().replace('\\', "/");
        assert!(read_file_inner(&root, &abs).await.is_err());
        assert!(list_dir_inner(&root, &abs).await.is_err());
        assert!(write_file_inner(&root, &abs, "x").await.is_err());

        let stat = stat_inner(&root, &abs).await.unwrap();
        assert!(!stat.exists);

        sync_fs::remove_dir_all(&outside).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_escape_is_rejected() {
        let (_dir, root) = make_root();
        let target = root.parent().unwrap().join("symlink_escape_target.txt");
        sync_fs::File::create(&target).unwrap().write_all(b"escaped").unwrap();
        let link = root.join("escape_link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        // Reading through the symlink should be blocked by canonicalize check
        assert!(read_file_inner(&root, "escape_link.txt").await.is_err());
        assert!(list_dir_inner(&root, "escape_link.txt").await.is_err());

        sync_fs::remove_file(&target).ok();
        sync_fs::remove_file(&link).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_parent_swapped_for_a_symlink_does_not_receive_the_write() {
        let (_dir, root) = make_root();
        let outside = tempfile::tempdir().unwrap();
        let parent = root.join("swap");
        sync_fs::create_dir(&parent).unwrap();
        let path = parent.join("secret.txt");
        sync_fs::remove_dir(&parent).unwrap();
        std::os::unix::fs::symlink(outside.path(), &parent).unwrap();
        let err = place_file(&root, &path, "swap/secret.txt", "nope").await.unwrap_err();
        assert!(err.contains("escapes"), "{err}");
        assert!(!outside.path().join("secret.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dangling_symlink_write_is_rejected() {
        let (_dir, root) = make_root();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("escaped.txt");
        std::os::unix::fs::symlink(&target, root.join("dangling.txt")).unwrap();
        assert!(write_file_inner(&root, "dangling.txt", "nope").await.is_err());
        assert!(!target.exists());
    }

    #[tokio::test]
    async fn cannot_delete_workspace_root() {
        let (_dir, root) = make_root();
        let err = remove_path_inner(&root, ".", true).await.unwrap_err();
        assert!(err.contains("workspace root"), "{err}");
        assert!(root.exists());
    }

    #[tokio::test]
    async fn write_and_remove_work_within_workspace() {
        let (_dir, root) = make_root();
        assert!(write_file_inner(&root, "new.txt", "content").await.is_ok());
        assert!(read_file_inner(&root, "new.txt").await.unwrap().content == "content");
        assert!(remove_path_inner(&root, "new.txt", false).await.is_ok());
        assert!(read_file_inner(&root, "new.txt").await.is_err());
    }

    #[tokio::test]
    async fn recursive_delete_removes_nested() {
        let (_dir, root) = make_root();
        sync_fs::create_dir_all(root.join("deep/a/b")).unwrap();
        sync_fs::File::create(root.join("deep/a/b/c.txt")).unwrap().write_all(b"deep").unwrap();
        assert!(remove_path_inner(&root, "deep", true).await.is_ok());
        let stat = stat_inner(&root, "deep").await.unwrap();
        assert!(!stat.exists);
    }
}

