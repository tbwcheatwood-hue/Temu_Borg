//! HTTP file API for the IDE file explorer.
//!
//! All paths are jail-checked with the same `sandbox::resolve` used by the
//! agent tool workspace, so the IDE cannot read or write outside the IDE
//! workspace root. Admin key required.

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{delete, get, post, put};
use axum::Router;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Instant, UNIX_EPOCH};
use tokio::fs;

use crate::data::gateway::{api_error, GatewayState};
use crate::data::gateway::node_api::authenticated_node_body;
use crate::identity::NodeId;
use crate::store::Store;
use crate::tools::sandbox;
use notify::Watcher;

const INDEX_TTL: std::time::Duration = std::time::Duration::from_millis(1500);
const MAX_INDEX_FILES: usize = 8_000;
const MAX_SEARCH_MATCHES: usize = 200;
const MAX_SEARCH_FILES: usize = 4_000;
const MAX_SEARCH_BYTES: u64 = 1_048_576;

/// Live IDE workspace root plus the cached file index.
#[derive(Clone)]
pub struct IdeWorkspace {
    root: Arc<RwLock<PathBuf>>,
    index: Arc<Mutex<Option<IndexCache>>>,
    index_gen: Arc<AtomicU64>,
    root_epoch: Arc<AtomicU64>,
    events: tokio::sync::broadcast::Sender<String>,
}

struct IndexCache {
    root: PathBuf,
    include_ignored: bool,
    generation: u64,
    built: Instant,
    files: Vec<IndexedFile>,
    truncated: bool,
}

impl IdeWorkspace {
    pub fn new(path: PathBuf) -> Self {
        let (events, _) = tokio::sync::broadcast::channel(64);
        Self {
            root: Arc::new(RwLock::new(path)),
            index: Arc::new(Mutex::new(None)),
            index_gen: Arc::new(AtomicU64::new(0)),
            root_epoch: Arc::new(AtomicU64::new(0)),
            events,
        }
    }

    pub fn root(&self) -> PathBuf {
        self.root.read().unwrap_or_else(|err| err.into_inner()).clone()
    }

    pub fn set_root(&self, path: PathBuf) {
        *self.root.write().unwrap_or_else(|err| err.into_inner()) = path;
        self.root_epoch.fetch_add(1, Ordering::Relaxed);
        self.invalidate();
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.events.subscribe()
    }

    fn publish(&self, event: String) {
        let _ = self.events.send(event);
    }

    fn root_epoch(&self) -> u64 {
        self.root_epoch.load(Ordering::Relaxed)
    }

    pub fn invalidate(&self) {
        self.index_gen.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut slot) = self.index.lock() {
            *slot = None;
        }
    }

    fn generation(&self) -> u64 {
        self.index_gen.load(Ordering::Relaxed)
    }
}

/// Router mounted under `/api/fs` with the admin-key middleware applied by
/// the caller.
pub fn router() -> Router<GatewayState> {
    Router::new()
        .route("/list", get(list_dir))
        .route("/stat", get(stat))
        .route("/read", get(read_file))
        .route("/write", put(write_file))
        .route("/mkdir", post(make_dir))
        .route("/file", post(create_file))
        .route("/rename", post(rename_path))
        .route("/duplicate", post(duplicate_path))
        .route("/delete", delete(remove_path))
        .route("/files", get(list_files))
        .route("/search", get(search_workspace))
        .route("/git", get(git_status))
        .route("/workspace", get(get_workspace).put(set_workspace))
        .route("/apply", post(super::patch::apply_patch))
        .route("/revert", post(super::patch::revert_patch))
}

#[derive(Deserialize)]
pub struct FsQuery {
    path: String,
    #[serde(default)]
    recursive: bool,
    #[serde(default)]
    include_ignored: bool,
}

#[derive(Serialize)]
pub struct Entry {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    size: u64,
    modified: Option<String>,
    #[serde(default)]
    ignored: bool,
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
    let root = state.ide_workspace.root();
    match list_dir_inner(&root, &query.path).await {
        Ok(mut entries) => {
            mark_ignored(&root, &query.path, &mut entries);
            if !query.include_ignored {
                entries.retain(|entry| !entry.ignored);
            }
            Json(ListResponse { path: query.path, entries }).into_response()
        }
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn stat(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
) -> impl IntoResponse {
    let root = state.ide_workspace.root();
    match stat_inner(&root, &query.path).await {
        Ok(stat) => Json(stat).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn read_file(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
) -> impl IntoResponse {
    let root = state.ide_workspace.root();
    match read_file_inner(&root, &query.path).await {
        Ok(resp) => Json(resp).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn write_file(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
    Json(body): Json<WriteBody>,
) -> impl IntoResponse {
    let root = state.ide_workspace.root();
    match write_file_inner(&root, &query.path, &body.content).await {
        Ok(msg) => {
            state.ide_workspace.invalidate();
            Json(OkResponse { ok: true, message: msg }).into_response()
        }
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn make_dir(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
) -> impl IntoResponse {
    let root = state.ide_workspace.root();
    match make_dir_inner(&root, &query.path).await {
        Ok(msg) => {
            state.ide_workspace.invalidate();
            Json(OkResponse { ok: true, message: msg }).into_response()
        }
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn create_file(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
) -> impl IntoResponse {
    let root = state.ide_workspace.root();
    match create_file_inner(&root, &query.path).await {
        Ok(msg) => {
            state.ide_workspace.invalidate();
            Json(OkResponse { ok: true, message: msg }).into_response()
        }
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn rename_path(
    State(state): State<GatewayState>,
    Json(body): Json<RenameBody>,
) -> impl IntoResponse {
    let root = state.ide_workspace.root();
    match rename_inner(&root, &body.from, &body.to).await {
        Ok(msg) => {
            state.ide_workspace.invalidate();
            Json(OkResponse { ok: true, message: msg }).into_response()
        }
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn duplicate_path(
    State(state): State<GatewayState>,
    Json(body): Json<DuplicateBody>,
) -> impl IntoResponse {
    let root = state.ide_workspace.root();
    match duplicate_inner(&root, &body.path, body.dest.as_deref()).await {
        Ok(resp) => {
            state.ide_workspace.invalidate();
            Json(resp).into_response()
        }
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn remove_path(
    State(state): State<GatewayState>,
    Query(query): Query<FsQuery>,
) -> impl IntoResponse {
    let root = state.ide_workspace.root();
    match remove_path_inner(&root, &query.path, query.recursive).await {
        Ok(msg) => {
            state.ide_workspace.invalidate();
            Json(OkResponse { ok: true, message: msg }).into_response()
        }
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn list_files(
    State(state): State<GatewayState>,
    Query(query): Query<FilesQuery>,
) -> impl IntoResponse {
    match cached_files(&state.ide_workspace, query.include_ignored).await {
        Ok(body) => Json(body).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn search_workspace(
    State(state): State<GatewayState>,
    Query(query): Query<SearchQuery>,
) -> impl IntoResponse {
    let root = state.ide_workspace.root();
    match search_inner(&root, &query.q, query.regex, query.include_ignored).await {
        Ok(body) => Json(body).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

async fn git_status(State(state): State<GatewayState>) -> impl IntoResponse {
    let root = state.ide_workspace.root();
    let files = git_status_inner(&root);
    Json(GitResponse { files }).into_response()
}

async fn get_workspace(State(state): State<GatewayState>) -> impl IntoResponse {
    let path = state.ide_workspace.root().to_string_lossy().to_string();
    let recent = state.swarm.store().recent_workspaces().unwrap_or_default();
    Json(WorkspaceResponse { path, recent }).into_response()
}

async fn set_workspace(
    State(state): State<GatewayState>,
    Json(body): Json<WorkspaceBody>,
) -> impl IntoResponse {
    match switch_workspace(&state.ide_workspace, state.swarm.store().as_ref(), &body.path) {
        Ok((path, recent)) => Json(WorkspaceResponse {
            path: path.to_string_lossy().to_string(),
            recent,
        })
        .into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn list_dir_inner(root: &Path, user_path: &str) -> Result<Vec<Entry>, String> {
    let user_path = normalize_user_path(user_path);
    let user_path = user_path.as_str();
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
            ignored: false,
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

async fn stat_inner(root: &Path, user_path: &str) -> Result<StatResponse, String> {
    let user_path = normalize_user_path(user_path);
    let user_path = user_path.as_str();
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
    let user_path = normalize_user_path(user_path);
    let user_path = user_path.as_str();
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
    let user_path = normalize_user_path(user_path);
    let user_path = user_path.as_str();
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
    let user_path = normalize_user_path(user_path);
    let user_path = user_path.as_str();
    let path = sandbox::resolve(root, user_path)?;
    fs::create_dir_all(&path).await.map_err(|e| e.to_string())?;
    Ok(format!("created directory {}", user_path))
}

async fn remove_path_inner(root: &Path, user_path: &str, recursive: bool) -> Result<String, String> {
    let user_path = normalize_user_path(user_path);
    let user_path = user_path.as_str();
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

#[derive(Deserialize)]
struct RenameBody {
    from: String,
    to: String,
}

#[derive(Deserialize)]
struct DuplicateBody {
    path: String,
    #[serde(default)]
    dest: Option<String>,
}

#[derive(Serialize)]
struct DuplicateResponse {
    ok: bool,
    path: String,
    message: String,
}

#[derive(Deserialize)]
struct FilesQuery {
    #[serde(default)]
    include_ignored: bool,
}

#[derive(Serialize, Clone)]
struct IndexedFile {
    path: String,
    ignored: bool,
}

#[derive(Serialize)]
struct FilesResponse {
    files: Vec<IndexedFile>,
    truncated: bool,
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
    #[serde(default)]
    regex: bool,
    #[serde(default)]
    include_ignored: bool,
}

#[derive(Serialize, Clone)]
struct SearchHit {
    path: String,
    line: u32,
    column: u32,
    preview: String,
}

#[derive(Serialize)]
struct SearchResponse {
    matches: Vec<SearchHit>,
    truncated: bool,
}

#[derive(Serialize, Clone, PartialEq, Eq)]
struct GitFile {
    path: String,
    status: String,
}

#[derive(Serialize)]
struct GitResponse {
    files: Vec<GitFile>,
}

#[derive(Deserialize)]
struct WorkspaceBody {
    path: String,
}

#[derive(Serialize)]
struct WorkspaceResponse {
    path: String,
    recent: Vec<String>,
}

async fn create_file_inner(root: &Path, user_path: &str) -> Result<String, String> {
    let user_path = normalize_user_path(user_path);
    let user_path = user_path.as_str();
    let path = sandbox::resolve(root, user_path)?;
    if fs::try_exists(&path).await.unwrap_or(false) {
        return Err(format!("{user_path} already exists"));
    }
    place_file(root, &path, user_path, "").await?;
    Ok(format!("created {user_path}"))
}

async fn rename_inner(root: &Path, from: &str, to: &str) -> Result<String, String> {
    let from = normalize_user_path(from);
    let to = normalize_user_path(to);
    let from = from.as_str();
    let to = to.as_str();
    let source = sandbox::resolve(root, from)?;
    let dest = sandbox::resolve(root, to)?;
    let root_real = fs::canonicalize(root).await.map_err(|e| e.to_string())?;
    if source == root_real {
        return Err("cannot rename the workspace root".into());
    }
    if !fs::try_exists(&source).await.unwrap_or(false) {
        return Err(format!("{from} does not exist"));
    }
    if fs::try_exists(&dest).await.unwrap_or(false) {
        return Err(format!("{to} already exists"));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).await.map_err(|e| e.to_string())?;
        let parent_real = fs::canonicalize(parent).await.map_err(|e| e.to_string())?;
        if parent_real != root_real && !parent_real.starts_with(&root_real) {
            return Err("path escapes the workspace".into());
        }
    }
    fs::rename(&source, &dest).await.map_err(|e| e.to_string())?;
    Ok(format!("moved {from} to {to}"))
}

async fn duplicate_inner(root: &Path, from: &str, dest: Option<&str>) -> Result<DuplicateResponse, String> {
    let from = normalize_user_path(from);
    let from = from.as_str();
    let dest_owned = dest.map(normalize_user_path);
    let dest = dest_owned.as_deref();
    let source = sandbox::resolve(root, from)?;
    if !fs::try_exists(&source).await.unwrap_or(false) {
        return Err(format!("{from} does not exist"));
    }
    let dest_rel = match dest {
        Some(path) if !path.trim().is_empty() => path.to_string(),
        _ => unique_copy_name(root, from).await?,
    };
    let target = sandbox::resolve(root, &dest_rel)?;
    if fs::try_exists(&target).await.unwrap_or(false) {
        return Err(format!("{dest_rel} already exists"));
    }
    let meta = fs::symlink_metadata(&source).await.map_err(|e| e.to_string())?;
    if meta.is_dir() {
        copy_dir_recursive(&source, &target).await?;
    } else {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).await.map_err(|e| e.to_string())?;
        }
        fs::copy(&source, &target).await.map_err(|e| e.to_string())?;
    }
    Ok(DuplicateResponse {
        ok: true,
        path: dest_rel.clone(),
        message: format!("duplicated {from} to {dest_rel}"),
    })
}

async fn unique_copy_name(root: &Path, from: &str) -> Result<String, String> {
    let path = Path::new(from);
    let parent = path.parent().unwrap_or(Path::new(""));
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("copy");
    let ext = path.extension().and_then(|s| s.to_str());
    for n in 0..100 {
        let name = if n == 0 {
            match ext {
                Some(ext) => format!("{stem} copy.{ext}"),
                None => format!("{stem} copy"),
            }
        } else {
            match ext {
                Some(ext) => format!("{stem} copy {n}.{ext}"),
                None => format!("{stem} copy {n}"),
            }
        };
        let rel = if parent.as_os_str().is_empty() {
            name
        } else {
            format!("{}/{}", parent.to_string_lossy().replace('\\', "/"), name)
        };
        let candidate = sandbox::resolve(root, &rel)?;
        if !fs::try_exists(&candidate).await.unwrap_or(false) {
            return Ok(rel);
        }
    }
    Err("could not find a unique copy name".into())
}

async fn copy_dir_recursive(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).await.map_err(|e| e.to_string())?;
    let mut read_dir = fs::read_dir(from).await.map_err(|e| e.to_string())?;
    while let Some(entry) = read_dir.next_entry().await.map_err(|e| e.to_string())? {
        let dest = to.join(entry.file_name());
        let meta = entry.metadata().await.map_err(|e| e.to_string())?;
        if meta.is_dir() {
            Box::pin(copy_dir_recursive(&entry.path(), &dest)).await?;
        } else {
            fs::copy(entry.path(), &dest).await.map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn mark_ignored(root: &Path, dir: &str, entries: &mut [Entry]) {
    let ignores = load_ignores(root);
    let prefix = dir.trim_matches('/').trim_start_matches("./");
    for entry in entries.iter_mut() {
        let rel = if prefix.is_empty() || prefix == "." {
            entry.name.clone()
        } else {
            format!("{prefix}/{}", entry.name)
        };
        let is_dir = entry.kind == "dir";
        entry.ignored = hard_skip(&entry.name) || ignores.ignored(&rel, is_dir);
    }
}

fn hard_skip(name: &str) -> bool {
    matches!(name, ".git" | "target" | "node_modules")
}

fn normalize_user_path(path: &str) -> String {
    let text = path.trim().replace('\\', "/");
    let text = text.trim_start_matches("./");
    if text.is_empty() { ".".into() } else { text.to_string() }
}

struct IgnoreSet {
    patterns: Vec<IgnorePat>,
}

struct IgnorePat {
    negated: bool,
    dir_only: bool,
    anchored: bool,
    glob: String,
}

impl IgnoreSet {
    fn ignored(&self, rel: &str, is_dir: bool) -> bool {
        let mut ignored = false;
        for pat in &self.patterns {
            if pat.matches(rel, is_dir) {
                ignored = !pat.negated;
            }
        }
        ignored
    }
}

impl IgnorePat {
    fn matches(&self, rel: &str, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        let rel = rel.trim_start_matches("./");
        if self.glob.contains('/') || self.anchored {
            glob_match(&self.glob, rel)
        } else {
            rel.split('/').any(|part| glob_match(&self.glob, part))
        }
    }
}

fn load_ignores(root: &Path) -> IgnoreSet {
    let mut patterns = Vec::new();
    let file = root.join(".gitignore");
    if let Ok(text) = std::fs::read_to_string(file) {
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let negated = line.starts_with('!');
            let mut body = if negated { &line[1..] } else { line };
            body = body.trim();
            if body.is_empty() {
                continue;
            }
            let dir_only = body.ends_with('/');
            if dir_only {
                body = body.trim_end_matches('/');
            }
            let anchored = body.starts_with('/');
            if anchored {
                body = body.trim_start_matches('/');
            }
            patterns.push(IgnorePat {
                negated,
                dir_only,
                anchored,
                glob: body.replace('\\', "/"),
            });
        }
    }
    IgnoreSet { patterns }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    glob_match_rec(pattern.as_bytes(), text.as_bytes())
}

fn glob_match_rec(pattern: &[u8], text: &[u8]) -> bool {
    let mut pi = 0;
    let mut ti = 0;
    let mut star_p = None;
    let mut star_t = 0;
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == b'?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == b'*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(saved) = star_p {
            pi = saved + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }
    pi == pattern.len()
}

async fn cached_files(workspace: &IdeWorkspace, include_ignored: bool) -> Result<FilesResponse, String> {
    let root = workspace.root();
    let generation = workspace.generation();
    if let Ok(slot) = workspace.index.lock()
        && let Some(cache) = slot.as_ref()
        && cache.root == root
        && cache.include_ignored == include_ignored
        && cache.generation == generation
        && cache.built.elapsed() < INDEX_TTL
    {
        return Ok(FilesResponse {
            files: cache.files.clone(),
            truncated: cache.truncated,
        });
    }
    let built = walk_files(&root, include_ignored)?;
    if let Ok(mut slot) = workspace.index.lock() {
        *slot = Some(IndexCache {
            root,
            include_ignored,
            generation,
            built: Instant::now(),
            files: built.files.clone(),
            truncated: built.truncated,
        });
    }
    Ok(built)
}

fn walk_files(root: &Path, include_ignored: bool) -> Result<FilesResponse, String> {
    let ignores = load_ignores(root);
    let mut files = Vec::new();
    let mut truncated = false;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let read = match std::fs::read_dir(&dir) {
            Ok(read) => read,
            Err(_) => continue,
        };
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == "." || name == ".." {
                continue;
            }
            let hard = hard_skip(&name);
            if hard {
                continue;
            }
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let ignored = ignores.ignored(&rel, is_dir);
            if ignored && !include_ignored {
                continue;
            }
            if is_dir {
                stack.push(path);
            } else if files.len() >= MAX_INDEX_FILES {
                truncated = true;
            } else {
                files.push(IndexedFile { path: rel, ignored });
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(FilesResponse { files, truncated })
}

async fn search_inner(
    root: &Path,
    query: &str,
    regex: bool,
    include_ignored: bool,
) -> Result<SearchResponse, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("query is empty".into());
    }
    if regex {
        regex::Regex::new(query).map_err(|e| format!("invalid regex: {e}"))?;
    }
    let root = root.to_path_buf();
    let query = query.to_string();
    tokio::task::spawn_blocking(move || search_blocking(&root, &query, regex, include_ignored))
        .await
        .map_err(|e| e.to_string())?
}

fn search_blocking(root: &Path, query: &str, regex: bool, include_ignored: bool) -> Result<SearchResponse, String> {
    let matcher = if regex {
        Some(regex::Regex::new(query).map_err(|e| format!("invalid regex: {e}"))?)
    } else {
        None
    };
    let index = walk_files(root, include_ignored)?;
    let mut matches = Vec::new();
    let mut truncated = index.truncated;
    for (scanned, file) in index.files.iter().enumerate() {
        if scanned >= MAX_SEARCH_FILES || matches.len() >= MAX_SEARCH_MATCHES {
            truncated = true;
            break;
        }
        let path = root.join(&file.path);
        let meta = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if !meta.is_file() || meta.len() > MAX_SEARCH_BYTES {
            continue;
        }
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(_) => continue,
        };
        if bytes.contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (idx, line) in text.lines().enumerate() {
            if matches.len() >= MAX_SEARCH_MATCHES {
                truncated = true;
                break;
            }
            let found = if let Some(re) = &matcher {
                re.find(line).map(|m| m.start())
            } else {
                line.find(query)
            };
            let Some(byte) = found else { continue };
            let column = line[..byte].chars().count() as u32 + 1;
            matches.push(SearchHit {
                path: file.path.clone(),
                line: idx as u32 + 1,
                column,
                preview: preview_line(line, byte),
            });
        }
    }
    Ok(SearchResponse { matches, truncated })
}

fn preview_line(line: &str, byte: usize) -> String {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    const MAX: usize = 180;
    if trimmed.chars().count() <= MAX {
        return trimmed.to_string();
    }
    let start = trimmed[..byte.min(trimmed.len())].chars().count().saturating_sub(40);
    let chars: String = trimmed.chars().skip(start).take(MAX).collect();
    if start == 0 { chars } else { format!("…{chars}") }
}

fn git_status_inner(root: &Path) -> Vec<GitFile> {
    let output = match std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()
    {
        Ok(output) => output,
        Err(_) => return Vec::new(),
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_porcelain(&String::from_utf8_lossy(&output.stdout))
}

fn parse_porcelain(text: &str) -> Vec<GitFile> {
    let mut files = Vec::new();
    for line in text.lines() {
        if line.len() < 4 {
            continue;
        }
        let status = porcelain_code(&line[..2]);
        let mut path = line[3..].trim();
        if let Some((_, dest)) = path.split_once(" -> ") {
            path = dest.trim();
        }
        let path = unquote(path).replace('\\', "/");
        if path.is_empty() {
            continue;
        }
        files.push(GitFile { path, status: status.to_string() });
    }
    files
}

fn porcelain_code(xy: &str) -> &'static str {
    if xy == "??" {
        return "U";
    }
    let chars: Vec<char> = xy.chars().collect();
    let x = chars.first().copied().unwrap_or(' ');
    let y = chars.get(1).copied().unwrap_or(' ');
    for flag in [x, y] {
        match flag {
            'R' | 'C' => return "R",
            'A' => return "A",
            'D' => return "D",
            'U' => return "U",
            'M' => return "M",
            _ => {}
        }
    }
    "M"
}

fn unquote(path: &str) -> String {
    let trimmed = path.trim().trim_matches('"');
    trimmed.replace("\\\"", "\"").replace("\\\\", "\\")
}

pub fn switch_workspace(workspace: &IdeWorkspace, store: &Store, path: &str) -> Result<(PathBuf, Vec<String>), String> {
    let candidate = PathBuf::from(path.trim());
    if !candidate.is_dir() {
        return Err("workspace path is not a directory".into());
    }
    let canon = std::fs::canonicalize(&candidate).map_err(|e| e.to_string())?;
    workspace.set_root(canon.clone());
    let recent = store
        .remember_workspace(&canon.to_string_lossy())
        .map_err(|e| e.to_string())?;
    Ok((canon, recent))
}

fn query_flag(query: &str, key: &str) -> bool {
    matches!(query_value(query, key).as_deref(), Some("1") | Some("true") | Some("yes"))
}

fn query_value(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(k) == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = &value[i + 1..i + 3];
                if let Ok(decoded) = u8::from_str_radix(hex, 16) {
                    out.push(decoded);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn run_op(state: &GatewayState, method: &Method, op: &str, query: &str, body: &[u8]) -> Response {
    let root = state.ide_workspace.root();
    let op = op.trim_matches('/');
    let result = match (method, op) {
        (&Method::GET, "list") => {
            let path = query_value(query, "path").unwrap_or_else(|| ".".into());
            let include_ignored = query_flag(query, "include_ignored");
            match list_dir_inner(&root, &path).await {
                Ok(mut entries) => {
                    mark_ignored(&root, &path, &mut entries);
                    if !include_ignored {
                        entries.retain(|entry| !entry.ignored);
                    }
                    Ok(Json(ListResponse { path, entries }).into_response())
                }
                Err(err) => Err(err),
            }
        }
        (&Method::GET, "stat") => {
            let path = query_value(query, "path").unwrap_or_else(|| ".".into());
            stat_inner(&root, &path).await.map(|stat| Json(stat).into_response())
        }
        (&Method::GET, "read") => {
            let path = query_value(query, "path").unwrap_or_default();
            read_file_inner(&root, &path).await.map(|resp| Json(resp).into_response())
        }
        (&Method::PUT, "write") => {
            let path = query_value(query, "path").unwrap_or_default();
            let content = serde_json::from_slice::<WriteBody>(body)
                .map(|body| body.content)
                .unwrap_or_default();
            match write_file_inner(&root, &path, &content).await {
                Ok(message) => {
                    state.ide_workspace.invalidate();
                    Ok(Json(OkResponse { ok: true, message }).into_response())
                }
                Err(err) => Err(err),
            }
        }
        (&Method::POST, "mkdir") => {
            let path = query_value(query, "path").unwrap_or_default();
            match make_dir_inner(&root, &path).await {
                Ok(message) => {
                    state.ide_workspace.invalidate();
                    Ok(Json(OkResponse { ok: true, message }).into_response())
                }
                Err(err) => Err(err),
            }
        }
        (&Method::POST, "file") => {
            let path = query_value(query, "path").unwrap_or_default();
            match create_file_inner(&root, &path).await {
                Ok(message) => {
                    state.ide_workspace.invalidate();
                    Ok(Json(OkResponse { ok: true, message }).into_response())
                }
                Err(err) => Err(err),
            }
        }
        (&Method::POST, "rename") => match serde_json::from_slice::<RenameBody>(body) {
            Ok(body) => match rename_inner(&root, &body.from, &body.to).await {
                Ok(message) => {
                    state.ide_workspace.invalidate();
                    Ok(Json(OkResponse { ok: true, message }).into_response())
                }
                Err(err) => Err(err),
            },
            Err(err) => Err(err.to_string()),
        },
        (&Method::POST, "duplicate") => match serde_json::from_slice::<DuplicateBody>(body) {
            Ok(body) => match duplicate_inner(&root, &body.path, body.dest.as_deref()).await {
                Ok(resp) => {
                    state.ide_workspace.invalidate();
                    Ok(Json(resp).into_response())
                }
                Err(err) => Err(err),
            },
            Err(err) => Err(err.to_string()),
        },
        (&Method::DELETE, "delete") => {
            let path = query_value(query, "path").unwrap_or_default();
            let recursive = query_flag(query, "recursive");
            match remove_path_inner(&root, &path, recursive).await {
                Ok(message) => {
                    state.ide_workspace.invalidate();
                    Ok(Json(OkResponse { ok: true, message }).into_response())
                }
                Err(err) => Err(err),
            }
        }
        (&Method::GET, "files") => {
            cached_files(&state.ide_workspace, query_flag(query, "include_ignored"))
                .await
                .map(|body| Json(body).into_response())
        }
        (&Method::GET, "search") => {
            let q = query_value(query, "q").unwrap_or_default();
            search_inner(&root, &q, query_flag(query, "regex"), query_flag(query, "include_ignored"))
                .await
                .map(|body| Json(body).into_response())
        }
        (&Method::GET, "git") => Ok(Json(GitResponse { files: git_status_inner(&root) }).into_response()),
        (&Method::GET, "workspace") => {
            let path = state.ide_workspace.root().to_string_lossy().to_string();
            let recent = state.swarm.store().recent_workspaces().unwrap_or_default();
            Ok(Json(WorkspaceResponse { path, recent }).into_response())
        }
        (&Method::PUT, "workspace") => match serde_json::from_slice::<WorkspaceBody>(body) {
            Ok(body) => match switch_workspace(&state.ide_workspace, state.swarm.store().as_ref(), &body.path) {
                Ok((path, recent)) => Ok(Json(WorkspaceResponse {
                    path: path.to_string_lossy().to_string(),
                    recent,
                })
                .into_response()),
                Err(err) => Err(err),
            },
            Err(err) => Err(err.to_string()),
        },
        _ => Err(format!("unknown filesystem operation {op}")),
    };
    match result {
        Ok(response) => response,
        Err(err) => api_error(StatusCode::BAD_REQUEST, err),
    }
}

/// Admin route that serves the local workspace or forwards to a connected peer.
pub async fn proxy_node_fs(
    State(state): State<GatewayState>,
    AxumPath((node_id, rest)): AxumPath<(String, String)>,
    req: Request,
) -> Response {
    let method = req.method().clone();
    let query = req.uri().query().unwrap_or("").to_string();
    let bytes = match axum::body::to_bytes(req.into_body(), state.max_body_bytes).await {
        Ok(bytes) => bytes,
        Err(_) => return api_error(StatusCode::PAYLOAD_TOO_LARGE, "body too large or unreadable"),
    };
    if node_id == state.swarm.identity().to_hex() {
        return run_op(&state, &method, &rest, &query, &bytes).await;
    }
    let Ok(id) = NodeId::try_from(node_id.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "invalid node id");
    };
    let Some(info) = state.swarm.node_info(&id) else {
        return api_error(StatusCode::NOT_FOUND, "node is not connected");
    };
    let addr = std::net::SocketAddr::new(info.address, info.api_port);
    let path = format!("/api/node/ide/fs/{}", rest.trim_start_matches('/'));
    match state.node_client.exchange_bytes(addr, method, &path, &query, &bytes).await {
        Ok((status, payload)) => Response::builder()
            .status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY))
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload))
            .unwrap_or_else(|_| api_error(StatusCode::BAD_GATEWAY, "peer response could not be forwarded")),
        Err(err) => api_error(StatusCode::BAD_GATEWAY, err.to_string()),
    }
}

/// Signed peer endpoint. The caller is already a trusted node.
pub async fn node_ide_fs(State(state): State<GatewayState>, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let bytes = match authenticated_node_body(&state, req).await {
        Ok((_, bytes)) => bytes,
        Err(response) => return response,
    };
    let op = path.trim_start_matches("/api/node/ide/fs/");
    run_op(&state, &method, op, &query, &bytes).await
}

const WATCH_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(200);

/// Watch the active workspace and publish debounced `fs_changed` events.
/// Rebinds when the workspace root changes.
pub fn spawn_watcher(workspace: IdeWorkspace, mut shutdown: tokio::sync::watch::Receiver<bool>) {
    tokio::spawn(async move {
        let mut epoch = workspace.root_epoch();
        loop {
            if *shutdown.borrow() {
                return;
            }
            let root = std::fs::canonicalize(workspace.root()).unwrap_or_else(|_| workspace.root());
            let (tx, mut rx) = tokio::sync::mpsc::channel::<PathBuf>(512);
            let mut watcher = match notify::recommended_watcher(
                move |result: Result<notify::Event, notify::Error>| {
                    let Ok(event) = result else { return };
                    if matches!(event.kind, notify::EventKind::Access(_) | notify::EventKind::Other) {
                        return;
                    }
                    for path in event.paths {
                        let _ = tx.try_send(path);
                    }
                },
            ) {
                Ok(watcher) => watcher,
                Err(_) => {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    continue;
                }
            };
            if watch_workspace(&mut watcher, &root).is_err() {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                continue;
            }
            let mut pending = Vec::new();
            let sleep = tokio::time::sleep(WATCH_DEBOUNCE);
            tokio::pin!(sleep);
            sleep.as_mut().reset(tokio::time::Instant::now() + std::time::Duration::from_secs(3600));
            let mut armed = false;
            loop {
                tokio::select! {
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            return;
                        }
                    }
                    incoming = rx.recv() => {
                        let Some(path) = incoming else { break };
                        if path.is_dir() && watched_relative(&root, &path).is_some() {
                            let _ = watcher.watch(&path, notify::RecursiveMode::NonRecursive);
                        }
                        if let Some(rel) = watched_relative(&root, &path) {
                            if !pending.iter().any(|existing| existing == &rel) {
                                pending.push(rel);
                            }
                            armed = true;
                            sleep.as_mut().reset(tokio::time::Instant::now() + WATCH_DEBOUNCE);
                        }
                    }
                    _ = &mut sleep, if armed => {
                        let paths = std::mem::take(&mut pending);
                        armed = false;
                        sleep.as_mut().reset(tokio::time::Instant::now() + std::time::Duration::from_secs(3600));
                        if paths.is_empty() {
                            continue;
                        }
                        workspace.invalidate();
                        let git = git_status_inner(&root);
                        workspace.publish(serde_json::json!({
                            "type": "fs_changed",
                            "paths": paths,
                            "git": git,
                        }).to_string());
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {
                        if workspace.root_epoch() != epoch {
                            epoch = workspace.root_epoch();
                            break;
                        }
                    }
                }
            }
            drop(watcher);
        }
    });
}

fn watch_workspace(watcher: &mut notify::RecommendedWatcher, root: &Path) -> Result<(), notify::Error> {
    watcher.watch(root, notify::RecursiveMode::NonRecursive)?;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else { continue };
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if hard_skip(&name) {
                continue;
            }
            let path = entry.path();
            if path.is_dir() && watcher.watch(&path, notify::RecursiveMode::NonRecursive).is_ok() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

fn watched_relative(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let text = rel.to_string_lossy().replace('\\', "/");
    if text.is_empty() || text.split('/').any(hard_skip) {
        return None;
    }
    Some(text)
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
        let nested = read_file_inner(&root, "sub\\nested.txt").await.unwrap();
        assert_eq!(nested.content, "nested");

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

    #[tokio::test]
    async fn crud_rename_move_and_duplicate() {
        let (_dir, root) = make_root();
        assert!(create_file_inner(&root, "notes/todo.txt").await.is_ok());
        assert!(read_file_inner(&root, "notes/todo.txt").await.unwrap().content.is_empty());
        assert!(create_file_inner(&root, "notes/todo.txt").await.is_err());
        assert!(make_dir_inner(&root, "notes/extra").await.is_ok());
        assert!(rename_inner(&root, "notes/todo.txt", "notes/extra/todo.txt").await.is_ok());
        assert!(read_file_inner(&root, "notes/extra/todo.txt").await.is_ok());
        let copied = duplicate_inner(&root, "notes/extra/todo.txt", None).await.unwrap();
        assert!(copied.path.contains("todo copy"));
        assert!(read_file_inner(&root, &copied.path).await.is_ok());
        assert!(remove_path_inner(&root, "notes", true).await.is_ok());
        assert!(!stat_inner(&root, "notes").await.unwrap().exists);
    }

    #[tokio::test]
    async fn search_returns_line_column_and_honors_gitignore() {
        let (_dir, root) = make_root();
        sync_fs::write(root.join(".gitignore"), "secret.txt\n").unwrap();
        sync_fs::write(root.join("secret.txt"), "needle hidden\n").unwrap();
        sync_fs::write(root.join("visible.txt"), "line one\nneedle visible\n").unwrap();
        let hits = search_inner(&root, "needle", false, false).await.unwrap();
        assert!(hits.matches.iter().any(|hit| hit.path == "visible.txt" && hit.line == 2 && hit.column == 1));
        assert!(hits.matches.iter().all(|hit| hit.path != "secret.txt"));
        let with_ignored = search_inner(&root, "needle", false, true).await.unwrap();
        assert!(with_ignored.matches.iter().any(|hit| hit.path == "secret.txt"));
        let regex_hits = search_inner(&root, r"nee\w+", true, false).await.unwrap();
        assert!(!regex_hits.matches.is_empty());
        let listed = walk_files(&root, false).unwrap();
        assert!(listed.files.iter().all(|file| file.path != "secret.txt"));
        assert!(listed.files.iter().any(|file| file.path == "visible.txt"));
    }

    #[test]
    fn porcelain_maps_status_letters() {
        let files = parse_porcelain(" M src/a.rs\n?? new.txt\nD  gone.txt\nA  added.txt\nR  old.txt -> renamed.txt\n");
        let status = |path: &str| files.iter().find(|file| file.path == path).map(|file| file.status.as_str());
        assert_eq!(status("src/a.rs"), Some("M"));
        assert_eq!(status("new.txt"), Some("U"));
        assert_eq!(status("gone.txt"), Some("D"));
        assert_eq!(status("added.txt"), Some("A"));
        assert_eq!(status("renamed.txt"), Some("R"));
    }

    #[test]
    fn git_status_is_empty_outside_a_repository() {
        let dir = TempDir::new().unwrap();
        assert!(git_status_inner(dir.path()).is_empty());
    }

    #[test]
    fn switching_workspace_updates_root_and_recents() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("state.sqlite")).unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        sync_fs::create_dir_all(&first).unwrap();
        sync_fs::create_dir_all(&second).unwrap();
        let workspace = IdeWorkspace::new(first.clone());
        let (path, recent) = switch_workspace(&workspace, &store, &second.to_string_lossy()).unwrap();
        assert_eq!(workspace.root(), path);
        assert_eq!(path, sync_fs::canonicalize(&second).unwrap());
        assert_eq!(recent[0], path.to_string_lossy());
        let again = store.recent_workspaces().unwrap();
        assert_eq!(again[0], path.to_string_lossy());
        assert!(switch_workspace(&workspace, &store, dir.path().join("missing").to_str().unwrap()).is_err());
    }

    #[test]
    fn watcher_ignores_git_target_and_node_modules() {
        let root = PathBuf::from("/work");
        assert_eq!(watched_relative(&root, Path::new("/work/src/main.rs")).as_deref(), Some("src/main.rs"));
        assert!(watched_relative(&root, Path::new("/work/.git/HEAD")).is_none());
        assert!(watched_relative(&root, Path::new("/work/target/debug/lib")).is_none());
        assert!(watched_relative(&root, Path::new("/work/node_modules/pkg/index.js")).is_none());
        assert!(watched_relative(&root, Path::new("/other/src/main.rs")).is_none());
    }

    #[tokio::test]
    async fn watcher_publishes_debounced_fs_changed_and_rebinds() {
        let dir = TempDir::new().unwrap();
        let workspace = IdeWorkspace::new(dir.path().to_path_buf());
        let mut events = workspace.subscribe();
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        spawn_watcher(workspace.clone(), shutdown);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        sync_fs::create_dir_all(dir.path().join("target")).unwrap();
        sync_fs::write(dir.path().join("target/junk.txt"), b"nope").unwrap();
        sync_fs::write(dir.path().join("keep.txt"), b"yes").unwrap();
        let payload = tokio::time::timeout(std::time::Duration::from_secs(3), events.recv())
            .await
            .expect("timed out waiting for fs_changed")
            .expect("watcher closed");
        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(value["type"], "fs_changed");
        assert!(value["git"].is_array(), "{payload}");
        let changed = value["paths"].as_array().cloned().unwrap_or_default();
        assert!(changed.iter().any(|path| path.as_str() == Some("keep.txt")), "{payload}");
        assert!(
            changed.iter().all(|path| path.as_str().map(|text| !text.contains("target/")).unwrap_or(false)),
            "{payload}"
        );

        let next = TempDir::new().unwrap();
        workspace.set_root(next.path().to_path_buf());
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        sync_fs::write(next.path().join("moved.txt"), b"next").unwrap();
        let rebound = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let payload = events.recv().await.expect("watcher closed");
                if payload.contains("moved.txt") {
                    return payload;
                }
            }
        })
        .await
        .expect("timed out waiting for rebound event");
        assert!(rebound.contains("moved.txt"));
        let _ = stop.send(true);
    }
}

