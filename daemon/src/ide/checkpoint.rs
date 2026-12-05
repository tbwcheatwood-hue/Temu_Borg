//! Per-turn workspace checkpoints.
//!
//! Inside a git work tree the snapshot also records `git write-tree` using a
//! private index, so the user's index is left alone. Revert restores the
//! file backup (and deletes files created after the snapshot). The HTTP
//! routes sit on the loopback IDE surface.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use axum::Router;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path as FsPath, PathBuf};
use std::process::Command;

use crate::data::gateway::{api_error, GatewayState};
use crate::tools::workspace;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    pub diff: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnDiff {
    pub turn_id: String,
    pub files: Vec<FileDiff>,
    pub added: usize,
    pub removed: usize,
    pub tree: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Manifest {
    turn_id: String,
    tree: Option<String>,
    files: Vec<String>,
    /// Paths created after the snapshot. Revert deletes these and leaves every
    /// other untracked file alone.
    #[serde(default)]
    created: Vec<String>,
}

pub fn router() -> Router<GatewayState> {
    Router::new()
        .route("/api/ide/checkpoints/{turn_id}/diff", get(diff_turn))
        .route("/api/ide/checkpoints/{turn_id}/revert", post(revert_turn))
}

async fn diff_turn(State(state): State<GatewayState>, Path(turn_id): Path<String>) -> impl IntoResponse {
    let root = state.ide_workspace.root();
    match diff(&root, &turn_id) {
        Ok(body) => Json(body).into_response(),
        Err(message) => api_error(StatusCode::BAD_REQUEST, message).into_response(),
    }
}

async fn revert_turn(State(state): State<GatewayState>, Path(turn_id): Path<String>) -> impl IntoResponse {
    let root = state.ide_workspace.root();
    match revert(&root, &turn_id) {
        Ok(message) => Json(serde_json::json!({"ok": true, "message": message})).into_response(),
        Err(message) => api_error(StatusCode::BAD_REQUEST, message).into_response(),
    }
}

pub fn create(root: &FsPath, turn_id: &str) -> Result<TurnDiff, String> {
    let turn_id = clean_id(turn_id)?;
    let root = std::fs::canonicalize(root).map_err(|e| format!("workspace unavailable: {e}"))?;
    let dir = checkpoint_dir(&root, &turn_id)?;
    if dir.join("manifest.json").is_file() {
        return diff(&root, &turn_id);
    }
    std::fs::create_dir_all(dir.join("files")).map_err(|e| e.to_string())?;
    let listed = workspace::list_files(&root, "**/*", 2000).unwrap_or_default();
    let mut files = Vec::new();
    for rel in listed.lines() {
        if rel.is_empty() || rel == "(no files)" || rel == "[truncated]" || rel.contains("..") {
            continue;
        }
        let src = root.join(rel);
        if !src.is_file() {
            continue;
        }
        let dest = dir.join("files").join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::copy(&src, &dest).map_err(|e| format!("snapshot {rel}: {e}"))?;
        files.push(rel.to_string());
    }
    files.sort();
    let tree = git_write_tree(&root);
    let manifest = Manifest { turn_id: turn_id.clone(), tree, files, created: Vec::new() };
    let raw = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("manifest.json"), raw).map_err(|e| e.to_string())?;
    diff(&root, &turn_id)
}

pub fn diff(root: &FsPath, turn_id: &str) -> Result<TurnDiff, String> {
    let turn_id = clean_id(turn_id)?;
    let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    let manifest = load_manifest(&root, &turn_id)?;
    let backup = checkpoint_dir(&root, &turn_id)?.join("files");
    let current = current_files(&root);
    let mut names: BTreeSet<String> = manifest.files.iter().cloned().collect();
    names.extend(current);
    let mut files = Vec::new();
    let mut added = 0usize;
    let mut removed = 0usize;
    for path in names {
        let old = std::fs::read_to_string(backup.join(&path)).unwrap_or_default();
        let new = std::fs::read_to_string(root.join(&path)).unwrap_or_default();
        if old == new {
            continue;
        }
        let (text, add, sub) = unified(&path, &old, &new);
        added += add;
        removed += sub;
        files.push(FileDiff { path, added: add, removed: sub, diff: text });
    }
    Ok(TurnDiff { turn_id, files, added, removed, tree: manifest.tree })
}

pub fn note_created(root: &FsPath, turn_id: &str, rel: &str) -> Result<(), String> {
    let turn_id = clean_id(turn_id)?;
    let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    let rel = normalize_rel(rel);
    if rel.is_empty() || rel.split('/').any(|part| part == "..") {
        return Ok(());
    }
    let mut manifest = load_manifest(&root, &turn_id)?;
    if manifest.files.iter().any(|file| file == &rel) || manifest.created.iter().any(|file| file == &rel) {
        return Ok(());
    }
    manifest.created.push(rel);
    write_manifest(&root, &turn_id, &manifest)
}

pub fn revert(root: &FsPath, turn_id: &str) -> Result<String, String> {
    let turn_id = clean_id(turn_id)?;
    let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    let manifest = load_manifest(&root, &turn_id)?;
    let backup = checkpoint_dir(&root, &turn_id)?.join("files");
    for rel in &manifest.created {
        let path = root.join(rel);
        if path.is_file() {
            std::fs::remove_file(&path).map_err(|e| format!("remove {rel}: {e}"))?;
        }
    }
    for rel in &manifest.files {
        let src = backup.join(rel);
        let dest = root.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::copy(&src, &dest).map_err(|e| format!("restore {rel}: {e}"))?;
    }
    Ok(format!("reverted {turn_id} ({} files)", manifest.files.len()))
}

fn current_files(root: &FsPath) -> Vec<String> {
    workspace::list_files(root, "**/*", 2000)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty() && *line != "(no files)" && *line != "[truncated]")
        .map(str::to_string)
        .collect()
}

fn normalize_rel(path: &str) -> String {
    path.trim().replace('\\', "/").trim_start_matches("./").trim_matches('/').to_string()
}

fn write_manifest(root: &FsPath, turn_id: &str, manifest: &Manifest) -> Result<(), String> {
    let raw = serde_json::to_string_pretty(manifest).map_err(|e| e.to_string())?;
    let path = checkpoint_dir(root, turn_id)?.join("manifest.json");
    std::fs::write(path, raw).map_err(|e| e.to_string())
}

fn load_manifest(root: &FsPath, turn_id: &str) -> Result<Manifest, String> {
    let path = checkpoint_dir(root, turn_id)?.join("manifest.json");
    let raw = std::fs::read_to_string(&path).map_err(|_| format!("checkpoint `{turn_id}` was not found"))?;
    serde_json::from_str(&raw).map_err(|e| e.to_string())
}

fn checkpoint_dir(root: &FsPath, turn_id: &str) -> Result<PathBuf, String> {
    let turn_id = clean_id(turn_id)?;
    Ok(root.join(".temu_borg").join("checkpoints").join(turn_id))
}

fn clean_id(turn_id: &str) -> Result<String, String> {
    let id = turn_id.trim();
    if id.is_empty() || id.len() > 80 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("turn id must be 1-80 letters, numbers, '_' or '-'".into());
    }
    Ok(id.to_string())
}

fn git_write_tree(root: &FsPath) -> Option<String> {
    let inside = Command::new("git").arg("-C").arg(root).args(["rev-parse", "--is-inside-work-tree"]).output().ok()?;
    if !inside.status.success() || String::from_utf8_lossy(&inside.stdout).trim() != "true" {
        return None;
    }
    let idx = root.join(".temu_borg").join("checkpoint.index");
    std::fs::create_dir_all(idx.parent()?).ok()?;
    let add = Command::new("git")
        .arg("-C")
        .arg(root)
        .env("GIT_INDEX_FILE", &idx)
        .args(["add", "-A", "--", ".", ":!.temu_borg"])
        .output()
        .ok()?;
    if !add.status.success() {
        return None;
    }
    let tree = Command::new("git").arg("-C").arg(root).env("GIT_INDEX_FILE", &idx).arg("write-tree").output().ok()?;
    if !tree.status.success() {
        return None;
    }
    let id = String::from_utf8_lossy(&tree.stdout).trim().to_string();
    if id.len() < 8 { None } else { Some(id) }
}

fn unified(path: &str, old: &str, new: &str) -> (String, usize, usize) {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut start = 0usize;
    while start < old_lines.len() && start < new_lines.len() && old_lines[start] == new_lines[start] {
        start += 1;
    }
    let mut old_end = old_lines.len();
    let mut new_end = new_lines.len();
    while old_end > start && new_end > start && old_lines[old_end - 1] == new_lines[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }
    let removed = old_end - start;
    let added = new_end - start;
    let mut diff = format!("--- a/{path}\n+++ b/{path}\n@@ -{start} +{start} @@\n");
    for line in &old_lines[start..old_end] {
        diff.push('-');
        diff.push_str(line);
        diff.push('\n');
        if diff.len() > 16_000 {
            break;
        }
    }
    for line in &new_lines[start..new_end] {
        if diff.len() > 16_000 {
            break;
        }
        diff.push('+');
        diff.push_str(line);
        diff.push('\n');
    }
    (diff, added, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_file_checkpoint_reverts_edits_and_new_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/b.txt"), "beta\n").unwrap();
        create(dir.path(), "turn-1").unwrap();
        std::fs::write(dir.path().join("a.txt"), "changed\n").unwrap();
        std::fs::write(dir.path().join("sub/b.txt"), "changed\n").unwrap();
        std::fs::write(dir.path().join("c.txt"), "new\n").unwrap();
        std::fs::write(dir.path().join("unrelated.txt"), "keep\n").unwrap();
        std::fs::remove_file(dir.path().join("sub/b.txt")).unwrap();
        note_created(dir.path(), "turn-1", "c.txt").unwrap();
        let diff = diff(dir.path(), "turn-1").unwrap();
        assert!(diff.files.len() >= 2, "{diff:?}");
        assert!(diff.added >= 2, "{diff:?}");
        revert(dir.path(), "turn-1").unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("a.txt")).unwrap(), "alpha\n");
        assert_eq!(std::fs::read_to_string(dir.path().join("sub/b.txt")).unwrap(), "beta\n");
        assert!(!dir.path().join("c.txt").exists());
        assert_eq!(std::fs::read_to_string(dir.path().join("unrelated.txt")).unwrap(), "keep\n");
    }

    #[test]
    fn git_write_tree_is_recorded_inside_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        let init = Command::new("git").arg("-C").arg(dir.path()).args(["init"]).output().expect("git");
        if !init.status.success() {
            return;
        }
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let snap = create(dir.path(), "turn-git").unwrap();
        assert!(snap.tree.as_deref().is_some_and(|id| id.len() >= 8), "tree {:?}", snap.tree);
    }

    #[test]
    fn rejects_a_turn_id_that_escapes_the_checkpoint_dir() {
        let dir = tempfile::tempdir().unwrap();
        assert!(create(dir.path(), "../escape").is_err());
        assert!(diff(dir.path(), "a/b").is_err());
    }
}
