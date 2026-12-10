//! Workspace memory REST API, repo-memory sync, and its telemetry.
//!
//! Memories live in SQLite (WAL + FTS5) and mirror into
//! `<workspace>/.temu-borg/memory.md`; the managed digest block lives in
//! `<workspace>/AGENTS.md`. Write routes report the workspace dirty, so the
//! debounced export runs from the file watcher instead of inside the request.
//!
//! Every manual sync records a `memory_sync` span and publishes a
//! `memory_sync` event on `/api/swarm/tail`.

use super::{GatewayState, api_error, api_error_with_category};
use crate::repo_memory::{
    jail, memory_id_for, now_ms, MemoryKind, SyncConfigPatch, SyncDirection, SyncError, SyncReport,
    SyncRequest, SYNC_TOOL_NAME,
};
use crate::store::{MemoryRecord, Store};
use crate::trace::{TraceContext, TraceStore};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use std::path::Path as FsPath;
use std::sync::Arc;

const MAX_LIMIT: usize = 500;
const MAX_TITLE: usize = 200;
const MAX_BODY: usize = 64 * 1024;
const MAX_TAGS: usize = 32;

/// Query for the memory list. `q` switches to FTS5 search.
#[derive(Debug, Deserialize)]
pub struct MemoryQuery {
    pub workspace: String,
    limit: Option<usize>,
    offset: Option<usize>,
    q: Option<String>,
}

/// Query for routes that only need a workspace.
#[derive(Debug, Deserialize)]
pub struct WorkspaceQuery {
    pub workspace: String,
}

/// Body of `POST /api/memories`.
#[derive(Debug, Clone, Deserialize)]
pub struct MemoryInput {
    pub workspace: String,
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub pinned: bool,
}

/// Body of `PATCH /api/memories/{id}`. Absent fields stay untouched.
#[derive(Debug, Default, Deserialize)]
pub struct MemoryPatch {
    kind: Option<String>,
    title: Option<String>,
    body: Option<String>,
    tags: Option<Vec<String>>,
    pinned: Option<bool>,
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

pub async fn list_memories(
    State(state): State<GatewayState>,
    Query(query): Query<MemoryQuery>,
) -> Response {
    let workspace = match jail::canonical_workspace(&query.workspace) {
        Ok(path) => path,
        Err(error) => return sync_error_response(&error),
    };
    let key = path_str(&workspace);
    let limit = query.limit.unwrap_or(100).clamp(1, MAX_LIMIT);
    let offset = query.offset.unwrap_or(0);
    let search = query
        .q
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let store = state.swarm.store();
    let listing = store
        .run_blocking(move |store| match search {
            Some(text) => {
                let hits = store.search_workspace_memories(&key, &text, limit)?;
                let total = hits.len();
                Ok((hits, total))
            }
            None => store.list_workspace_memories(&key, limit, offset),
        })
        .await;
    match listing {
        Ok((memories, total)) => axum::Json(json!({
            "memories": memories.iter().map(memory_json).collect::<Vec<_>>(),
            "total": total,
            "workspace": path_str(&workspace),
        }))
        .into_response(),
        Err(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not read workspace memories: {error}"),
        ),
    }
}

pub async fn create_memory(
    State(state): State<GatewayState>,
    axum::Json(input): axum::Json<MemoryInput>,
) -> Response {
    let workspace = match jail::canonical_workspace(&input.workspace) {
        Ok(path) => path,
        Err(error) => return sync_error_response(&error),
    };
    let memory = match build_memory(&path_str(&workspace), input) {
        Ok(memory) => memory,
        Err(error) => return sync_error_response(&error),
    };
    let store = state.swarm.store();
    let for_write = memory.clone();
    match store
        .run_blocking(move |store| store.upsert_memory(&for_write))
        .await
    {
        Ok(()) => {
            state.repo_memory.note_change(&workspace);
            (StatusCode::CREATED, axum::Json(json!({ "memory": memory_json(&memory) }))).into_response()
        }
        Err(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not store memory: {error}"),
        ),
    }
}

pub async fn update_memory(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    axum::Json(patch): axum::Json<MemoryPatch>,
) -> Response {
    let store = state.swarm.store();
    let id_for_task = id.clone();
    let joined = store
        .run_blocking(move |store| Ok(apply_patch(store, &id_for_task, patch)))
        .await;
    let result = match joined {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error),
        Err(error) => Err(SyncError::Io {
            detail: format!("{error:#}"),
        }),
    };
    match result {
        Ok(Some(memory)) => {
            if let Ok(workspace) = jail::canonical_workspace(&memory.workspace) {
                state.repo_memory.note_change(&workspace);
            }
            axum::Json(json!({ "memory": memory_json(&memory) })).into_response()
        }
        Ok(None) => api_error(StatusCode::NOT_FOUND, format!("memory {id} does not exist")),
        Err(error) => sync_error_response(&error),
    }
}

pub async fn delete_memory(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Response {
    let store = state.swarm.store();
    let id_for_task = id.clone();
    let result = store
        .run_blocking(move |store| match store.get_memory(&id_for_task)? {
            Some(memory) => {
                // Record the removal first: an import must be able to tell this
                // delete from an id it never knew, and keep the file version.
                store.record_tombstone(&memory)?;
                let removed = store.delete_memory(&id_for_task)?;
                Ok((removed, memory.workspace))
            }
            None => Ok((false, String::new())),
        })
        .await;
    match result {
        Ok((true, workspace)) => {
            if let Ok(root) = jail::canonical_workspace(&workspace) {
                state.repo_memory.note_change(&root);
            }
            axum::Json(json!({ "deleted": true })).into_response()
        }
        Ok((false, _)) => api_error(StatusCode::NOT_FOUND, format!("memory {id} does not exist")),
        Err(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not delete memory: {error}"),
        ),
    }
}

pub async fn sync_status(
    State(state): State<GatewayState>,
    Query(query): Query<WorkspaceQuery>,
) -> Response {
    let workspace = match jail::canonical_workspace(&query.workspace) {
        Ok(path) => path,
        Err(error) => return sync_error_response(&error),
    };
    match state.repo_memory.status(&workspace) {
        Ok(status) => axum::Json(status).into_response(),
        Err(error) => sync_error_response(&error),
    }
}

pub async fn run_sync(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    axum::Json(request): axum::Json<SyncRequest>,
) -> Response {
    let workspace = match jail::canonical_workspace(&request.workspace) {
        Ok(path) => path,
        Err(error) => return sync_error_response(&error),
    };
    let trace = TraceContext::from_header(headers.get("traceparent").and_then(|v| v.to_str().ok()));
    let started = std::time::Instant::now();
    let direction = request.direction;
    let include_agents_md = request.include_agents_md;
    let hub = Arc::clone(&state.repo_memory);
    let workspace_for_task = workspace.clone();
    let joined = tokio::task::spawn_blocking(move || {
        hub.sync(&workspace_for_task, direction, include_agents_md)
    })
    .await;
    let result = match joined {
        Ok(result) => result,
        Err(join_error) => Err(SyncError::Io {
            detail: format!("repo memory sync task failed: {join_error}"),
        }),
    };
    match result {
        Ok(report) => {
            let detail = crate::tools::service::sync_detail(&report);
            publish_sync(&state, &trace, direction, &report, true, &detail, started);
            axum::Json(report).into_response()
        }
        Err(error) => {
            publish_sync(
                &state,
                &trace,
                direction,
                &SyncReport::default(),
                false,
                &format!("{}: {}", error.code(), error.message()),
                started,
            );
            sync_error_response(&error)
        }
    }
}

pub async fn set_sync_config(
    State(state): State<GatewayState>,
    axum::Json(patch): axum::Json<SyncConfigPatch>,
) -> Response {
    let workspace = match jail::canonical_workspace(&patch.workspace) {
        Ok(path) => path,
        Err(error) => return sync_error_response(&error),
    };
    match state.repo_memory.set_config(&workspace, &patch) {
        Ok(status) => axum::Json(status).into_response(),
        Err(error) => sync_error_response(&error),
    }
}

// ---------------------------------------------------------------------------
// Telemetry
// ---------------------------------------------------------------------------

/// Announce a finished sync on the swarm tail and record its span under the
/// caller's `traceparent`.
pub(super) fn publish_sync(
    state: &GatewayState,
    trace: &TraceContext,
    direction: SyncDirection,
    report: &SyncReport,
    ok: bool,
    detail: &str,
    started: std::time::Instant,
) {
    let node_id = state.swarm.identity().to_hex();
    let node_name = state.swarm.config().node.name.clone();
    state
        .mcp_router
        .tail_hub()
        .publish(crate::ide::tail::SwarmTailEvent {
            kind: "memory_sync".into(),
            source_node: node_name.clone(),
            target_node: node_name,
            source_node_id: Some(node_id.clone()),
            target_node_id: Some(node_id.clone()),
            traffic_type: Some("mcp".into()),
            tool_name: Some(SYNC_TOOL_NAME.into()),
            tool: Some(SYNC_TOOL_NAME.into()),
            status: if ok { "ok".into() } else { "error".into() },
            exit_code: Some(if ok { 0 } else { 1 }),
            latency_ms: Some(started.elapsed().as_millis() as u64),
            message: Some(detail.to_string()),
            trace_id: Some(trace.trace_id.clone()),
            span_id: Some(trace.span_id.clone()),
            ..Default::default()
        });
    crate::trace::record_async(
        Arc::clone(&state.traces),
        trace.clone(),
        crate::trace::SPAN_MEMORY_SYNC,
        started,
        ok,
        json!({
            "direction": direction_str(direction),
            "exported": report.exported,
            "imported": report.imported,
            "updated": report.updated,
            "conflicts": report.conflicts,
        }),
        Some(node_id),
    );
}

/// Tail + span sink for syncs started from the MCP tool, where no HTTP
/// `traceparent` exists. The tool call owns its own root trace.
pub struct SyncEventSink {
    tail: Arc<crate::ide::tail::SwarmTailHub>,
    traces: Arc<TraceStore>,
    node_name: String,
    node_id: String,
}

impl SyncEventSink {
    pub fn new(
        tail: Arc<crate::ide::tail::SwarmTailHub>,
        traces: Arc<TraceStore>,
        node_name: String,
        node_id: String,
    ) -> Self {
        Self {
            tail,
            traces,
            node_name,
            node_id,
        }
    }
}

impl crate::tools::service::MemorySyncEvents for SyncEventSink {
    fn published(&self, report: &SyncReport, direction: SyncDirection, detail: &str) {
        let trace = TraceContext::new_root();
        let ok = !detail.contains(": memory_sync_");
        let started = std::time::Instant::now();
        self.tail.publish(crate::ide::tail::SwarmTailEvent {
            kind: "memory_sync".into(),
            source_node: self.node_name.clone(),
            target_node: self.node_name.clone(),
            source_node_id: Some(self.node_id.clone()),
            target_node_id: Some(self.node_id.clone()),
            traffic_type: Some("mcp".into()),
            tool_name: Some(SYNC_TOOL_NAME.into()),
            tool: Some(SYNC_TOOL_NAME.into()),
            status: if ok { "ok".into() } else { "error".into() },
            exit_code: Some(if ok { 0 } else { 1 }),
            latency_ms: Some(started.elapsed().as_millis() as u64),
            message: Some(detail.to_string()),
            trace_id: Some(trace.trace_id.clone()),
            span_id: Some(trace.span_id.clone()),
            ..Default::default()
        });
        crate::trace::record_async(
            Arc::clone(&self.traces),
            trace,
            crate::trace::SPAN_MEMORY_SYNC,
            started,
            ok,
            json!({
                "direction": direction_str(direction),
                "exported": report.exported,
                "imported": report.imported,
                "updated": report.updated,
                "conflicts": report.conflicts,
            }),
            Some(self.node_id.clone()),
        );
    }
}

fn direction_str(direction: SyncDirection) -> &'static str {
    match direction {
        SyncDirection::Export => "export",
        SyncDirection::Import => "import",
        SyncDirection::Both => "both",
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (unit tested without a router)
// ---------------------------------------------------------------------------

/// Validate and normalise one new memory. The caller already resolved the
/// workspace, so this function only touches the payload.
pub(super) fn build_memory(workspace: &str, input: MemoryInput) -> Result<MemoryRecord, SyncError> {
    let kind = MemoryKind::parse(&input.kind).ok_or_else(|| SyncError::Invalid {
        detail: format!(
            "kind must be pinned, procedural, semantic or episodic (got {})",
            input.kind
        ),
    })?;
    let title = input.title.trim().to_string();
    if title.is_empty() {
        return Err(SyncError::Invalid {
            detail: "title must not be empty".into(),
        });
    }
    if title.chars().count() > MAX_TITLE {
        return Err(SyncError::Invalid {
            detail: format!("title is longer than {MAX_TITLE} characters"),
        });
    }
    let body = normalize_body(&input.body);
    if body.len() > MAX_BODY {
        return Err(SyncError::Invalid {
            detail: format!("body is larger than {MAX_BODY} bytes"),
        });
    }
    let tags = normalize_tags(input.tags);
    if tags.len() > MAX_TAGS {
        return Err(SyncError::Invalid {
            detail: format!("more than {MAX_TAGS} tags"),
        });
    }
    let now = now_ms();
    let content_hash = MemoryRecord::compute_content_hash(kind.as_str(), &title, &body, &tags);
    Ok(MemoryRecord {
        id: memory_id_for(workspace, &title),
        workspace: workspace.to_string(),
        kind: kind.as_str().to_string(),
        title,
        body,
        tags,
        pinned: input.pinned,
        content_hash,
        last_synced_hash: None,
        last_synced_at: None,
        sync_source: "api".into(),
        created_at: now,
        updated_at: now,
    })
}

/// Apply a patch to a stored row. `Ok(None)` means the id does not exist.
pub(super) fn apply_patch(
    store: &Store,
    id: &str,
    patch: MemoryPatch,
) -> Result<Option<MemoryRecord>, SyncError> {
    let Some(mut memory) = store.get_memory(id)? else {
        return Ok(None);
    };
    if let Some(raw_kind) = patch.kind {
        let kind = MemoryKind::parse(&raw_kind).ok_or_else(|| SyncError::Invalid {
            detail: format!(
                "kind must be pinned, procedural, semantic or episodic (got {raw_kind})"
            ),
        })?;
        memory.kind = kind.as_str().to_string();
    }
    if let Some(title) = patch.title {
        let title = title.trim().to_string();
        if title.is_empty() {
            return Err(SyncError::Invalid {
                detail: "title must not be empty".into(),
            });
        }
        if title.chars().count() > MAX_TITLE {
            return Err(SyncError::Invalid {
                detail: format!("title is longer than {MAX_TITLE} characters"),
            });
        }
        memory.title = title;
    }
    if let Some(body) = patch.body {
        let body = normalize_body(&body);
        if body.len() > MAX_BODY {
            return Err(SyncError::Invalid {
                detail: format!("body is larger than {MAX_BODY} bytes"),
            });
        }
        memory.body = body;
    }
    if let Some(tags) = patch.tags {
        let tags = normalize_tags(tags);
        if tags.len() > MAX_TAGS {
            return Err(SyncError::Invalid {
                detail: format!("more than {MAX_TAGS} tags"),
            });
        }
        memory.tags = tags;
    }
    if let Some(pinned) = patch.pinned {
        memory.pinned = pinned;
    }
    memory.content_hash = MemoryRecord::compute_content_hash(
        &memory.kind,
        &memory.title,
        &memory.body,
        &memory.tags,
    );
    memory.updated_at = now_ms();
    store.upsert_memory(&memory)?;
    Ok(Some(memory))
}

fn normalize_body(body: &str) -> String {
    body.replace("\r\n", "\n").replace('\r', "\n").trim_end().to_string()
}

fn normalize_tags(tags: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tag in tags {
        let tag = tag.trim();
        if tag.is_empty() || out.iter().any(|existing| existing == tag) {
            continue;
        }
        out.push(tag.to_string());
    }
    out
}

/// JSON view of a stored memory, so the wire shape stays explicit.
pub(super) fn memory_json(memory: &MemoryRecord) -> serde_json::Value {
    json!({
        "id": &memory.id,
        "workspace": &memory.workspace,
        "kind": &memory.kind,
        "title": &memory.title,
        "body": &memory.body,
        "tags": &memory.tags,
        "pinned": memory.pinned,
        "content_hash": &memory.content_hash,
        "last_synced_hash": &memory.last_synced_hash,
        "last_synced_at": memory.last_synced_at,
        "sync_source": &memory.sync_source,
        "created_at": memory.created_at,
        "updated_at": memory.updated_at,
    })
}

/// One structured error body for every repo-memory failure.
pub(super) fn sync_error_response(error: &SyncError) -> Response {
    let status = StatusCode::from_u16(error.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    api_error_with_category(status, error.code(), error.message())
}

fn path_str(path: &FsPath) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo_memory::hub::RepoMemoryHub;

    fn temp_store(dir: &tempfile::TempDir) -> Arc<Store> {
        Arc::new(Store::open(&dir.path().join("mem.db")).expect("open store"))
    }

    fn workspace(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).expect("workspace");
        std::fs::canonicalize(root).expect("canonical workspace")
    }

    fn input(root: &FsPath, title: &str) -> MemoryInput {
        MemoryInput {
            workspace: root.to_string_lossy().into_owned(),
            kind: "procedural".into(),
            title: title.into(),
            body: "run cargo test\r\nbefore every commit".into(),
            tags: vec![" build ".into(), "build".into(), "".into()],
            pinned: false,
        }
    }

    #[test]
    fn build_memory_normalizes_and_rejects_bad_input() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = workspace(&dir);
        let memory = build_memory(&path_str(&root), input(&root, "  Build  ")).expect("valid");
        assert_eq!(memory.title, "Build");
        assert_eq!(memory.body, "run cargo test\nbefore every commit");
        assert_eq!(memory.tags, vec!["build".to_string()]);
        assert_eq!(memory.kind, "procedural");
        assert!(memory.id.starts_with("mem_"));

        let mut blank = input(&root, "   ");
        assert!(matches!(
            build_memory(&path_str(&root), blank.clone()),
            Err(SyncError::Invalid { .. })
        ));
        blank.title = "x".into();
        blank.kind = "bogus".into();
        assert!(matches!(
            build_memory(&path_str(&root), blank),
            Err(SyncError::Invalid { .. })
        ));
        let mut huge = input(&root, "ok");
        huge.tags = (0..40).map(|i| format!("t{i}")).collect();
        assert!(matches!(
            build_memory(&path_str(&root), huge),
            Err(SyncError::Invalid { .. })
        ));
    }

    #[test]
    fn create_update_delete_round_trip_and_hash_moves() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = workspace(&dir);
        let store = temp_store(&dir);
        let memory = build_memory(&path_str(&root), input(&root, "Build")).expect("built");
        store.upsert_memory(&memory).expect("insert");
        let first_hash = memory.content_hash.clone();

        let patched = apply_patch(
            &store,
            &memory.id,
            MemoryPatch {
                body: Some("new body".into()),
                pinned: Some(true),
                ..MemoryPatch::default()
            },
        )
        .expect("patch")
        .expect("exists");
        assert_eq!(patched.body, "new body");
        assert!(patched.pinned);
        assert_ne!(patched.content_hash, first_hash);
        assert_eq!(patched.created_at, memory.created_at);

        let stored = store.get_memory(&memory.id).expect("get").expect("row");
        assert_eq!(stored.body, "new body");

        assert!(apply_patch(&store, "mem_missing", MemoryPatch::default())
            .expect("patch")
            .is_none());
        assert!(store.delete_memory(&memory.id).expect("delete"));
        assert!(store.get_memory(&memory.id).expect("get").is_none());
    }

    #[test]
    fn searchable_rows_reach_fts5_and_are_workspace_scoped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = workspace(&dir);
        let store = temp_store(&dir);
        let memory = build_memory(&path_str(&root), input(&root, "Thermal routing")).expect("built");
        store.upsert_memory(&memory).expect("insert");
        let other = build_memory("/somewhere/else", input(&root, "Thermal other")).expect("built");
        store.upsert_memory(&other).expect("insert");

        let hits = store
            .search_workspace_memories(&path_str(&root), "thermal", 10)
            .expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, memory.id);

        // A hostile FTS query must not surface a SQL error.
        assert!(store
            .search_workspace_memories(&path_str(&root), "\"(*: x", 10)
            .is_ok());
    }

    #[tokio::test]
    async fn fresh_workspace_status_is_uninitialized() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = workspace(&dir);
        let store = temp_store(&dir);
        let lockdown = Arc::new(crate::mcp::lockdown::McpLockdown::new());
        let hub = RepoMemoryHub::new(store, lockdown);
        let status = hub.status(&root).expect("status");
        assert_eq!(status.state, crate::repo_memory::SyncState::Uninitialized);
        assert_eq!(status.pending_exports, 0);
        assert!(status.ledger_path.ends_with(".temu-borg/memory.md"));
        assert!(status.agents_md_path.ends_with("AGENTS.md"));
    }

    #[test]
    fn errors_map_to_status_and_category() {
        let response = sync_error_response(&SyncError::Locked);
        assert_eq!(response.status(), StatusCode::LOCKED);
        assert_eq!(
            sync_error_response(&SyncError::OutsideWorkspace {
                path: "/etc".into(),
                reason: "outside".into(),
            })
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            sync_error_response(&SyncError::MalformedAgentsMarkers {
                detail: "unmatched".into()
            })
            .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            sync_error_response(&SyncError::UnknownWorkspace { path: "/nope".into() }).status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn sink_publishes_a_memory_sync_event() {
        let tail = Arc::new(crate::ide::tail::SwarmTailHub::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let traces = Arc::new(TraceStore::new(
            temp_store(&dir),
            &crate::config::TraceConfig::default(),
        ));
        let sink = SyncEventSink::new(
            Arc::clone(&tail),
            traces,
            "node-a".into(),
            "a".repeat(64),
        );
        let report = SyncReport {
            exported: 3,
            imported: 1,
            ..SyncReport::default()
        };
        crate::tools::service::MemorySyncEvents::published(
            &sink,
            &report,
            SyncDirection::Both,
            "exported 3 imported 1 updated 0 conflicts 0",
        );
        let (history, _) = tail.subscribe();
        let event = history.last().expect("published event");
        assert_eq!(event.kind, "memory_sync");
        assert_eq!(event.traffic_type.as_deref(), Some("mcp"));
        assert_eq!(event.tool_name.as_deref(), Some(SYNC_TOOL_NAME));
        assert_eq!(event.status, "ok");
        assert!(event
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("exported 3"));
        assert!(event.trace_id.is_some());
    }

}
