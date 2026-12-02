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
    const MAX: usize = 2_000_000; // 2 MiB cap for the editor path
    let (content, truncated) = if size > MAX {
        let text = String::from_utf8_lossy(&bytes[..MAX]).into_owned();
        (format!("{text}\n[truncated at {MAX} bytes]"), true)
    } else {
        (String::from_utf8_lossy(&bytes).into_owned(), false)
    };
    Ok(ReadResponse { path: user_path.to_string(), content, size, truncated })
}

async fn write_file_inner(root: &Path, user_path: &str, content: &str) -> Result<String, String> {
    const MAX_WRITE: usize = 5_000_000; // 5 MiB
    if content.len() > MAX_WRITE {
        return Err(format!("content exceeds {MAX_WRITE} bytes"));
    }
    let path = sandbox::resolve(root, user_path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await.map_err(|e| e.to_string())?;
    }
    fs::write(&path, content).await.map_err(|e| e.to_string())?;
    Ok(format!("wrote {} ({} bytes)", user_path, content.len()))
}

async fn make_dir_inner(root: &Path, user_path: &str) -> Result<String, String> {
    let path = sandbox::resolve(root, user_path)?;
    fs::create_dir_all(&path).await.map_err(|e| e.to_string())?;
    Ok(format!("created directory {}", user_path))
}

async fn remove_path_inner(root: &Path, user_path: &str, recursive: bool) -> Result<String, String> {
    let path = sandbox::resolve(root, user_path)?;
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Err(format!("{user_path} does not exist"));
    }
    if recursive {
        remove_dir_all_recursive(&path).await.map_err(|e| e.to_string())?;
        Ok(format!("removed {}", user_path))
    } else {
        let metadata = path.metadata().map_err(|e| e.to_string())?;
        if metadata.is_dir() && !metadata.is_symlink() {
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
    if path.is_dir() && !path.is_symlink() {
        let mut read_dir = fs::read_dir(path).await?;
        while let Some(entry) = read_dir.next_entry().await? {
            let child = entry.path();
            if child.is_dir() && !child.is_symlink() {
                Box::pin(remove_dir_all_recursive(&child)).await?;
            } else {
                fs::remove_file(&child).await?;
            }
        }
    }
    fs::remove_dir(path).await
}
