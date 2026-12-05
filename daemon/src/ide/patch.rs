//! Transactional, sandboxed patch application and one-click revert for the IDE.
//!
//! All file edits are validated against the workspace sandbox, verified for
//! expected file state (SHA-256), applied atomically via temp-file + rename,
//! and backed by bounded in-memory pre-image snapshots for conflict-checked
//! rollback.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::fs;

use crate::data::gateway::{api_error, api_error_with_category, GatewayState};
use crate::tools::sandbox;

const MAX_WRITE_BYTES: usize = 5_000_000;
const MAX_EDITS_PER_BATCH: usize = 64;
const MAX_SNAPSHOTS: usize = 200;

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

#[derive(Debug, Clone)]
struct SnapshotFile {
    path: String,
    existed_before: bool,
    original_bytes: Vec<u8>,
    after_sha256: String,
}

#[derive(Debug, Clone)]
struct PatchSnapshot {
    id: String,
    files: Vec<SnapshotFile>,
    reverted: bool,
}

#[derive(Debug, Default)]
struct SnapshotState {
    order: VecDeque<String>,
    entries: HashMap<String, PatchSnapshot>,
}

/// Bounded in-memory snapshot store for IDE patch revert.
#[derive(Debug, Default)]
pub struct IdeSnapshotStore {
    inner: Mutex<SnapshotState>,
}

impl IdeSnapshotStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn insert(&self, snapshot: PatchSnapshot) {
        let mut guard = self.inner.lock().expect("snapshot store poisoned");
        let id = snapshot.id.clone();
        guard.entries.insert(id.clone(), snapshot);
        guard.order.push_back(id);
        while guard.order.len() > MAX_SNAPSHOTS {
            if let Some(oldest) = guard.order.pop_front() {
                guard.entries.remove(&oldest);
            }
        }
    }

    fn get_cloned(&self, id: &str) -> Option<PatchSnapshot> {
        self.inner
            .lock()
            .expect("snapshot store poisoned")
            .entries
            .get(id)
            .cloned()
    }

    fn mark_reverted(&self, id: &str) {
        let mut guard = self.inner.lock().expect("snapshot store poisoned");
        if let Some(entry) = guard.entries.get_mut(id) {
            entry.reverted = true;
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum EditOperation {
    UnifiedDiff { diff: String },
    SearchReplace { search: String, replace: String },
    FullReplace { content: String },
}

#[derive(Debug, Deserialize)]
pub struct FileEditRequest {
    pub path: String,
    #[serde(flatten)]
    pub op: EditOperation,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub create_if_missing: bool,
}

#[derive(Debug, Deserialize)]
pub struct ApplyPatchRequest {
    pub edits: Vec<FileEditRequest>,
}

#[derive(Debug, Serialize)]
pub struct AppliedFileResult {
    pub path: String,
    pub created: bool,
    pub before_sha256: Option<String>,
    pub after_sha256: String,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub content: String,
}

#[derive(Debug, Serialize)]
pub struct ApplyPatchResponse {
    pub ok: bool,
    pub snapshot_id: String,
    pub files: Vec<AppliedFileResult>,
}

#[derive(Debug, Deserialize)]
pub struct RevertPatchRequest {
    pub snapshot_id: String,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Serialize)]
pub struct RevertedFileResult {
    pub path: String,
    pub restored: bool,
    pub deleted: bool,
    pub content: Option<String>,
    pub sha256: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RevertPatchResponse {
    pub ok: bool,
    pub snapshot_id: String,
    pub files: Vec<RevertedFileResult>,
}

#[derive(Debug)]
pub enum PatchError {
    BadRequest(String),
    Conflict { category: &'static str, message: String },
    NotFound(String),
    Internal(String),
}

impl PatchError {
    fn into_response(self) -> Response {
        match self {
            PatchError::BadRequest(msg) => api_error(StatusCode::BAD_REQUEST, msg),
            PatchError::Conflict { category, message } => {
                api_error_with_category(StatusCode::CONFLICT, category, message)
            }
            PatchError::NotFound(msg) => api_error(StatusCode::NOT_FOUND, msg),
            PatchError::Internal(msg) => api_error(StatusCode::INTERNAL_SERVER_ERROR, msg),
        }
    }
}

pub async fn apply_patch(
    State(state): State<GatewayState>,
    Json(req): Json<ApplyPatchRequest>,
) -> Response {
    let root = state.ide_workspace.root();
    match apply_patch_inner(&root, &state.ide_snapshots, req).await {
        Ok(resp) => Json(resp).into_response(),
        Err(err) => err.into_response(),
    }
}

pub async fn revert_patch(
    State(state): State<GatewayState>,
    Json(req): Json<RevertPatchRequest>,
) -> Response {
    let root = state.ide_workspace.root();
    match revert_patch_inner(&root, &state.ide_snapshots, req).await {
        Ok(resp) => Json(resp).into_response(),
        Err(err) => err.into_response(),
    }
}

struct StagedFile {
    user_path: String,
    resolved_path: PathBuf,
    existed_before: bool,
    original_bytes: Vec<u8>,
    before_sha256: Option<String>,
    new_bytes: Vec<u8>,
    new_text: String,
    after_sha256: String,
    added_lines: usize,
    removed_lines: usize,
}

pub async fn apply_patch_inner(
    root: &Path,
    snapshots: &Arc<IdeSnapshotStore>,
    req: ApplyPatchRequest,
) -> Result<ApplyPatchResponse, PatchError> {
    if req.edits.is_empty() {
        return Err(PatchError::BadRequest("edits must not be empty".into()));
    }
    if req.edits.len() > MAX_EDITS_PER_BATCH {
        return Err(PatchError::BadRequest(format!(
            "too many edits in one batch (max {MAX_EDITS_PER_BATCH})"
        )));
    }

    let mut seen_paths = HashSet::new();
    let mut staged = Vec::with_capacity(req.edits.len());

    for edit in req.edits {
        let resolved_path =
            sandbox::resolve(root, &edit.path).map_err(PatchError::BadRequest)?;
        if !seen_paths.insert(resolved_path.clone()) {
            return Err(PatchError::BadRequest(format!(
                "duplicate target path in batch: {}",
                edit.path
            )));
        }

        let (existed_before, original_bytes) = match fs::symlink_metadata(&resolved_path).await {
            Ok(meta) => {
                if meta.file_type().is_dir() {
                    return Err(PatchError::BadRequest(format!(
                        "{} is a directory",
                        edit.path
                    )));
                }
                if meta.file_type().is_symlink() {
                    let root_real = fs::canonicalize(root)
                        .await
                        .map_err(|e| PatchError::Internal(e.to_string()))?;
                    let target_real = fs::canonicalize(&resolved_path)
                        .await
                        .map_err(|_| PatchError::BadRequest("path escapes the workspace".into()))?;
                    if target_real != root_real && !target_real.starts_with(&root_real) {
                        return Err(PatchError::BadRequest("path escapes the workspace".into()));
                    }
                }
                let bytes = fs::read(&resolved_path)
                    .await
                    .map_err(|e| PatchError::Internal(format!("reading {}: {e}", edit.path)))?;
                (true, bytes)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !edit.create_if_missing {
                    return Err(PatchError::NotFound(format!(
                        "file does not exist: {}",
                        edit.path
                    )));
                }
                (false, Vec::new())
            }
            Err(e) => return Err(PatchError::Internal(e.to_string())),
        };

        let before_sha256 = if existed_before {
            Some(sha256_hex(&original_bytes))
        } else {
            None
        };

        if let Some(expected) = edit.expected_sha256.as_deref() {
            let expected_norm = expected.trim().to_ascii_lowercase();
            match &before_sha256 {
                Some(actual) if actual != &expected_norm => {
                    return Err(PatchError::Conflict {
                        category: "stale_file",
                        message: format!(
                            "{} changed on disk (expected {}, found {})",
                            edit.path, expected_norm, actual
                        ),
                    });
                }
                None if expected_norm != sha256_hex(b"") => {
                    return Err(PatchError::Conflict {
                        category: "stale_file",
                        message: format!("{} no longer exists on disk", edit.path),
                    });
                }
                _ => {}
            }
        }

        let orig_text = if existed_before {
            String::from_utf8(original_bytes.clone()).map_err(|_| {
                PatchError::BadRequest(format!("{} is not valid UTF-8", edit.path))
            })?
        } else {
            String::new()
        };

        let new_text = match edit.op {
            EditOperation::UnifiedDiff { diff } => {
                apply_unified_diff(&orig_text, &diff).map_err(|msg| {
                    PatchError::BadRequest(format!("{}: {msg}", edit.path))
                })?
            }
            EditOperation::SearchReplace { search, replace } => {
                if search.is_empty() {
                    return Err(PatchError::BadRequest(format!(
                        "{}: search block must not be empty",
                        edit.path
                    )));
                }
                let matches = orig_text.match_indices(&search).take(2).count();
                if matches == 0 {
                    return Err(PatchError::Conflict {
                        category: "stale_file",
                        message: format!(
                            "{}: search block did not match current file content",
                            edit.path
                        ),
                    });
                }
                if matches > 1 {
                    return Err(PatchError::BadRequest(format!(
                        "{}: search block matched multiple locations; provide more context",
                        edit.path
                    )));
                }
                orig_text.replacen(&search, &replace, 1)
            }
            EditOperation::FullReplace { content } => content,
        };

        if new_text.len() > MAX_WRITE_BYTES {
            return Err(PatchError::BadRequest(format!(
                "{}: resulting content exceeds {MAX_WRITE_BYTES} bytes",
                edit.path
            )));
        }

        let new_bytes = new_text.as_bytes().to_vec();
        let after_sha256 = sha256_hex(&new_bytes);
        let (added_lines, removed_lines) = diff_line_counts(&orig_text, &new_text);

        staged.push(StagedFile {
            user_path: edit.path,
            resolved_path,
            existed_before,
            original_bytes,
            before_sha256,
            new_bytes,
            new_text,
            after_sha256,
            added_lines,
            removed_lines,
        });
    }

    // Commit atomically across all staged files with reverse rollback on any write failure.
    let mut written_indices: Vec<usize> = Vec::with_capacity(staged.len());
    for (idx, item) in staged.iter().enumerate() {
        if let Err(err) = atomic_write_verified(root, &item.resolved_path, &item.new_bytes).await {
            let mut rollback_errors = Vec::new();
            for prev_idx in written_indices.iter().rev() {
                let prev = &staged[*prev_idx];
                let rb = if prev.existed_before {
                    atomic_write_verified(root, &prev.resolved_path, &prev.original_bytes).await
                } else {
                    fs::remove_file(&prev.resolved_path)
                        .await
                        .map_err(|e| e.to_string())
                };
                if let Err(rb_err) = rb {
                    rollback_errors.push(format!("{}: {rb_err}", prev.user_path));
                }
            }
            let detail = if rollback_errors.is_empty() {
                format!(
                    "failed writing {}: {err} (all prior changes rolled back)",
                    item.user_path
                )
            } else {
                format!(
                    "failed writing {}: {err}; rollback errors: {}",
                    item.user_path,
                    rollback_errors.join("; ")
                )
            };
            return Err(PatchError::Internal(detail));
        }
        written_indices.push(idx);
    }

    let snapshot_id = uuid::Uuid::new_v4().to_string();
    let snapshot_files = staged
        .iter()
        .map(|s| SnapshotFile {
            path: s.user_path.clone(),
            existed_before: s.existed_before,
            original_bytes: s.original_bytes.clone(),
            after_sha256: s.after_sha256.clone(),
        })
        .collect();
    snapshots.insert(PatchSnapshot {
        id: snapshot_id.clone(),
        files: snapshot_files,
        reverted: false,
    });

    let files = staged
        .into_iter()
        .map(|s| AppliedFileResult {
            path: s.user_path,
            created: !s.existed_before,
            before_sha256: s.before_sha256,
            after_sha256: s.after_sha256,
            added_lines: s.added_lines,
            removed_lines: s.removed_lines,
            content: s.new_text,
        })
        .collect();

    Ok(ApplyPatchResponse {
        ok: true,
        snapshot_id,
        files,
    })
}

pub async fn revert_patch_inner(
    root: &Path,
    snapshots: &Arc<IdeSnapshotStore>,
    req: RevertPatchRequest,
) -> Result<RevertPatchResponse, PatchError> {
    let snapshot = snapshots
        .get_cloned(&req.snapshot_id)
        .ok_or_else(|| PatchError::NotFound(format!("unknown snapshot: {}", req.snapshot_id)))?;
    if snapshot.reverted {
        return Err(PatchError::Conflict {
            category: "already_reverted",
            message: format!("snapshot {} has already been reverted", req.snapshot_id),
        });
    }

    let mut targets = Vec::with_capacity(snapshot.files.len());
    for file in &snapshot.files {
        let resolved_path =
            sandbox::resolve(root, &file.path).map_err(PatchError::BadRequest)?;
        let current_bytes = fs::read(&resolved_path).await.ok();
        if !req.force {
            match &current_bytes {
                Some(bytes) => {
                    let current_sha = sha256_hex(bytes);
                    if current_sha != file.after_sha256 {
                        return Err(PatchError::Conflict {
                            category: "conflict",
                            message: format!(
                                "{} was modified externally since patch was applied",
                                file.path
                            ),
                        });
                    }
                }
                None => {
                    return Err(PatchError::Conflict {
                        category: "conflict",
                        message: format!("{} was deleted since patch was applied", file.path),
                    });
                }
            }
        }
        targets.push((file, resolved_path, current_bytes));
    }

    let mut restored_indices: Vec<usize> = Vec::with_capacity(targets.len());
    for (idx, (file, resolved_path, _)) in targets.iter().enumerate() {
        let op_res = if file.existed_before {
            atomic_write_verified(root, resolved_path, &file.original_bytes).await
        } else if resolved_path.exists() {
            fs::remove_file(resolved_path)
                .await
                .map_err(|e| e.to_string())
        } else {
            Ok(())
        };
        if let Err(err) = op_res {
            for prev_idx in restored_indices.iter().rev() {
                let (prev_file, prev_path, prev_after) = &targets[*prev_idx];
                if let Some(bytes) = prev_after {
                    let _ = atomic_write_verified(root, prev_path, bytes).await;
                } else if !prev_file.existed_before {
                    let _ = fs::remove_file(prev_path).await;
                }
            }
            return Err(PatchError::Internal(format!(
                "failed reverting {}: {err}",
                file.path
            )));
        }
        restored_indices.push(idx);
    }

    snapshots.mark_reverted(&req.snapshot_id);

    let files = targets
        .into_iter()
        .map(|(file, _, _)| {
            if file.existed_before {
                let content = String::from_utf8_lossy(&file.original_bytes).into_owned();
                let sha = sha256_hex(&file.original_bytes);
                RevertedFileResult {
                    path: file.path.clone(),
                    restored: true,
                    deleted: false,
                    content: Some(content),
                    sha256: Some(sha),
                }
            } else {
                RevertedFileResult {
                    path: file.path.clone(),
                    restored: false,
                    deleted: true,
                    content: None,
                    sha256: None,
                }
            }
        })
        .collect();

    Ok(RevertPatchResponse {
        ok: true,
        snapshot_id: req.snapshot_id,
        files,
    })
}

/// Write `bytes` to `target` atomically via a temp file in the same directory
/// and `rename`, re-verifying canonical workspace containment to block symlink swaps.
async fn atomic_write_verified(root: &Path, target: &Path, bytes: &[u8]) -> Result<(), String> {
    let root_real = fs::canonicalize(root).await.map_err(|e| e.to_string())?;
    let parent = target
        .parent()
        .ok_or_else(|| "target path has no parent".to_string())?;
    fs::create_dir_all(parent).await.map_err(|e| e.to_string())?;
    let parent_real = fs::canonicalize(parent).await.map_err(|e| e.to_string())?;
    if parent_real != root_real && !parent_real.starts_with(&root_real) {
        return Err("path escapes the workspace".into());
    }
    if let Ok(meta) = fs::symlink_metadata(target).await
        && meta.file_type().is_symlink()
    {
        let target_real = fs::canonicalize(target)
            .await
            .map_err(|_| "path escapes the workspace".to_string())?;
        if target_real != root_real && !target_real.starts_with(&root_real) {
            return Err("path escapes the workspace".into());
        }
    }
    let tmp_name = format!(".lm-swarm-tmp-{}", uuid::Uuid::new_v4());
    let tmp_path = parent_real.join(tmp_name);
    fs::write(&tmp_path, bytes)
        .await
        .map_err(|e| format!("writing temp file: {e}"))?;
    if let Err(e) = fs::rename(&tmp_path, target).await {
        let _ = fs::remove_file(&tmp_path).await;
        return Err(format!("renaming temp file: {e}"));
    }
    Ok(())
}

/// Apply a unified diff to `original`. Validates hunk headers, context lines,
/// and deleted lines against `original`.
pub fn apply_unified_diff(original: &str, diff: &str) -> Result<String, String> {
    let had_trailing_nl = original.ends_with('\n');
    let orig_lines: Vec<&str> = if original.is_empty() {
        Vec::new()
    } else {
        let trimmed = original.strip_suffix('\n').unwrap_or(original);
        trimmed.split('\n').collect()
    };

    let diff_lines: Vec<&str> = diff.lines().collect();
    let mut hunks: Vec<(usize, usize, Vec<&str>)> = Vec::new();
    let mut i = 0usize;

    while i < diff_lines.len() {
        let line = diff_lines[i];
        if line.starts_with("@@") {
            let (old_start, old_count) = parse_hunk_header(line)?;
            i += 1;
            let mut body = Vec::new();
            while i < diff_lines.len() {
                let cur = diff_lines[i];
                if cur.starts_with("@@")
                    || cur.starts_with("diff --git ")
                    || cur.starts_with("--- ")
                {
                    break;
                }
                if cur.starts_with("\\ No newline at end of file") {
                    i += 1;
                    continue;
                }
                if cur.starts_with(' ') || cur.starts_with('+') || cur.starts_with('-') {
                    body.push(cur);
                } else if cur.is_empty() {
                    body.push(" ");
                } else {
                    return Err(format!("unexpected diff line: {cur}"));
                }
                i += 1;
            }
            hunks.push((old_start, old_count, body));
        } else {
            i += 1;
        }
    }

    if hunks.is_empty() {
        return Err("no unified diff hunks (@@ ... @@) found".into());
    }

    let mut out: Vec<String> = Vec::new();
    let mut cursor = 0usize;

    for (old_start, _old_count, body) in hunks {
        let start_idx = old_start.saturating_sub(1);
        if start_idx < cursor {
            return Err("overlapping unified diff hunks".into());
        }
        if start_idx > orig_lines.len() {
            return Err(format!(
                "hunk start line {} exceeds file length {}",
                old_start,
                orig_lines.len()
            ));
        }
        while cursor < start_idx {
            out.push(orig_lines[cursor].to_string());
            cursor += 1;
        }
        for entry in body {
            let (tag, content) = entry.split_at(1);
            match tag {
                " " => {
                    if cursor >= orig_lines.len() || orig_lines[cursor] != content {
                        let found = orig_lines.get(cursor).copied().unwrap_or("<EOF>");
                        return Err(format!(
                            "context mismatch at line {}: expected `{content}`, found `{found}`",
                            cursor + 1
                        ));
                    }
                    out.push(orig_lines[cursor].to_string());
                    cursor += 1;
                }
                "-" => {
                    if cursor >= orig_lines.len() || orig_lines[cursor] != content {
                        let found = orig_lines.get(cursor).copied().unwrap_or("<EOF>");
                        return Err(format!(
                            "deletion mismatch at line {}: expected `{content}`, found `{found}`",
                            cursor + 1
                        ));
                    }
                    cursor += 1;
                }
                "+" => {
                    out.push(content.to_string());
                }
                _ => return Err(format!("invalid hunk line prefix `{tag}`")),
            }
        }
    }

    while cursor < orig_lines.len() {
        out.push(orig_lines[cursor].to_string());
        cursor += 1;
    }

    if out.is_empty() {
        return Ok(String::new());
    }
    let mut joined = out.join("\n");
    if had_trailing_nl || original.is_empty() || diff.ends_with('\n') {
        joined.push('\n');
    }
    Ok(joined)
}

fn parse_hunk_header(header: &str) -> Result<(usize, usize), String> {
    let rest = header
        .strip_prefix("@@")
        .and_then(|s| s.split("@@").next())
        .ok_or_else(|| format!("malformed hunk header: {header}"))?
        .trim();
    let old_part = rest
        .split_whitespace()
        .find(|tok| tok.starts_with('-'))
        .ok_or_else(|| format!("missing old range in hunk header: {header}"))?;
    let nums = &old_part[1..];
    if let Some((start_s, count_s)) = nums.split_once(',') {
        let start = start_s
            .parse::<usize>()
            .map_err(|_| format!("invalid hunk start `{start_s}`"))?;
        let count = count_s
            .parse::<usize>()
            .map_err(|_| format!("invalid hunk count `{count_s}`"))?;
        Ok((start, count))
    } else {
        let start = nums
            .parse::<usize>()
            .map_err(|_| format!("invalid hunk start `{nums}`"))?;
        Ok((start, 1))
    }
}

fn diff_line_counts(before: &str, after: &str) -> (usize, usize) {
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    let mut prefix = 0usize;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix + prefix < a.len()
        && suffix + prefix < b.len()
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let removed = a.len().saturating_sub(prefix + suffix);
    let added = b.len().saturating_sub(prefix + suffix);
    (added, removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs as sync_fs;
    use tempfile::TempDir;

    fn make_workspace() -> (TempDir, PathBuf, Arc<IdeSnapshotStore>) {
        let dir = TempDir::new().unwrap();
        let root = dir.path().to_path_buf();
        sync_fs::write(root.join("alpha.txt"), "line1\nline2\nline3\n").unwrap();
        sync_fs::write(root.join("beta.txt"), "hello world\n").unwrap();
        (dir, root, Arc::new(IdeSnapshotStore::new()))
    }

    #[tokio::test]
    async fn apply_unified_diff_and_revert_restores_exact_bytes() {
        let (_dir, root, snapshots) = make_workspace();
        let diff = "--- a/alpha.txt\n+++ b/alpha.txt\n@@ -1,3 +1,3 @@\n line1\n-line2\n+line2_updated\n line3\n";
        let resp = apply_patch_inner(
            &root,
            &snapshots,
            ApplyPatchRequest {
                edits: vec![FileEditRequest {
                    path: "alpha.txt".into(),
                    op: EditOperation::UnifiedDiff { diff: diff.into() },
                    expected_sha256: Some(sha256_hex(b"line1\nline2\nline3\n")),
                    create_if_missing: false,
                }],
            },
        )
        .await
        .unwrap();

        assert!(resp.ok);
        assert_eq!(resp.files[0].added_lines, 1);
        assert_eq!(resp.files[0].removed_lines, 1);
        assert_eq!(
            sync_fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "line1\nline2_updated\nline3\n"
        );

        let rev = revert_patch_inner(
            &root,
            &snapshots,
            RevertPatchRequest {
                snapshot_id: resp.snapshot_id,
                force: false,
            },
        )
        .await
        .unwrap();
        assert!(rev.ok);
        assert!(rev.files[0].restored);
        assert_eq!(
            sync_fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "line1\nline2\nline3\n"
        );
    }

    #[tokio::test]
    async fn multi_file_apply_and_revert_deletes_newly_created_files() {
        let (_dir, root, snapshots) = make_workspace();
        let resp = apply_patch_inner(
            &root,
            &snapshots,
            ApplyPatchRequest {
                edits: vec![
                    FileEditRequest {
                        path: "beta.txt".into(),
                        op: EditOperation::SearchReplace {
                            search: "world".into(),
                            replace: "swarm".into(),
                        },
                        expected_sha256: None,
                        create_if_missing: false,
                    },
                    FileEditRequest {
                        path: "sub/new_file.txt".into(),
                        op: EditOperation::FullReplace {
                            content: "brand new\n".into(),
                        },
                        expected_sha256: None,
                        create_if_missing: true,
                    },
                ],
            },
        )
        .await
        .unwrap();

        assert_eq!(
            sync_fs::read_to_string(root.join("beta.txt")).unwrap(),
            "hello swarm\n"
        );
        assert_eq!(
            sync_fs::read_to_string(root.join("sub/new_file.txt")).unwrap(),
            "brand new\n"
        );

        let rev = revert_patch_inner(
            &root,
            &snapshots,
            RevertPatchRequest {
                snapshot_id: resp.snapshot_id,
                force: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(rev.files.len(), 2);
        assert_eq!(
            sync_fs::read_to_string(root.join("beta.txt")).unwrap(),
            "hello world\n"
        );
        assert!(!root.join("sub/new_file.txt").exists());
    }

    #[tokio::test]
    async fn stale_file_and_external_edit_conflicts_are_rejected() {
        let (_dir, root, snapshots) = make_workspace();
        let err = apply_patch_inner(
            &root,
            &snapshots,
            ApplyPatchRequest {
                edits: vec![FileEditRequest {
                    path: "alpha.txt".into(),
                    op: EditOperation::FullReplace {
                        content: "overwrite".into(),
                    },
                    expected_sha256: Some("0000".into()),
                    create_if_missing: false,
                }],
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PatchError::Conflict { category: "stale_file", .. }));
        assert_eq!(
            sync_fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "line1\nline2\nline3\n"
        );

        let resp = apply_patch_inner(
            &root,
            &snapshots,
            ApplyPatchRequest {
                edits: vec![FileEditRequest {
                    path: "alpha.txt".into(),
                    op: EditOperation::FullReplace {
                        content: "patched\n".into(),
                    },
                    expected_sha256: None,
                    create_if_missing: false,
                }],
            },
        )
        .await
        .unwrap();

        // Simulate user editing the file externally after patch apply.
        sync_fs::write(root.join("alpha.txt"), "newer user edit\n").unwrap();

        let rev_err = revert_patch_inner(
            &root,
            &snapshots,
            RevertPatchRequest {
                snapshot_id: resp.snapshot_id.clone(),
                force: false,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(rev_err, PatchError::Conflict { category: "conflict", .. }));
        assert_eq!(
            sync_fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "newer user edit\n"
        );
    }

    #[tokio::test]
    async fn path_traversal_and_batch_validation_prevent_partial_writes() {
        let (_dir, root, snapshots) = make_workspace();
        let outside = root.parent().unwrap().join("escape_patch.txt");

        let err = apply_patch_inner(
            &root,
            &snapshots,
            ApplyPatchRequest {
                edits: vec![
                    FileEditRequest {
                        path: "alpha.txt".into(),
                        op: EditOperation::FullReplace {
                            content: "should not be written".into(),
                        },
                        expected_sha256: None,
                        create_if_missing: false,
                    },
                    FileEditRequest {
                        path: "../escape_patch.txt".into(),
                        op: EditOperation::FullReplace {
                            content: "evil".into(),
                        },
                        expected_sha256: None,
                        create_if_missing: true,
                    },
                ],
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PatchError::BadRequest(_)));
        assert!(!outside.exists());
        assert_eq!(
            sync_fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "line1\nline2\nline3\n"
        );
    }
}
