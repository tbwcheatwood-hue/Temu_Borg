//! Debounced watcher for `<workspace>/.temu-borg/memory.md`.
//!
//! An external agent (Cursor, Cline, Freebuff) or a human can edit the ledger
//! at any time. The watcher turns such an edit into one import+export pass, and
//! ignores the files the daemon itself just wrote by comparing the SHA-256 of
//! the bytes on disk with the hash recorded at write time.

use super::sync::SyncEngine;
use super::{conflicts_path, ledger_path, SyncDirection};
use notify::Watcher;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Quiet period after the last filesystem event before a sync runs.
const DEBOUNCE: Duration = Duration::from_millis(400);

/// Watch the ledger directory of one workspace. Returns `None` when the watcher
/// cannot start; the caller keeps working without automatic import.
pub fn spawn_memory_watcher(
    engine: Arc<SyncEngine>,
    workspace: PathBuf,
) -> Option<tokio::task::JoinHandle<()>> {
    let ledger = ledger_path(&workspace);
    let dir = ledger.parent()?.to_path_buf();
    if let Err(err) = std::fs::create_dir_all(&dir) {
        tracing::warn!(
            path = %dir.display(),
            error = %err,
            "repo-memory watcher disabled: cannot create the ledger directory"
        );
        return None;
    }
    let conflicts = conflicts_path(&workspace);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let mut watcher = match notify::recommended_watcher(
        move |result: Result<notify::Event, notify::Error>| {
            let Ok(event) = result else { return };
            if matches!(
                event.kind,
                notify::EventKind::Access(_) | notify::EventKind::Other
            ) {
                return;
            }
            for path in event.paths {
                let _ = tx.send(path);
            }
        },
    ) {
        Ok(watcher) => watcher,
        Err(err) => {
            tracing::warn!(
                path = %dir.display(),
                error = %err,
                "repo-memory watcher disabled: notify could not start"
            );
            return None;
        }
    };

    if let Err(err) = watcher.watch(&dir, notify::RecursiveMode::NonRecursive) {
        tracing::warn!(
            path = %dir.display(),
            error = %err,
            "repo-memory watcher disabled: the ledger directory cannot be watched"
        );
        return None;
    }

    Some(tokio::spawn(async move {
        // Keep the watcher alive for as long as this task runs.
        let _watcher = watcher;
        while let Some(first) = rx.recv().await {
            let mut touched = vec![first];
            // Coalesce the burst a single editor save produces.
            while let Ok(Some(path)) = tokio::time::timeout(DEBOUNCE, rx.recv()).await {
                touched.push(path);
            }

            // Only a ledger edit needs a sync; the conflict log is ours.
            let ledger_touched = touched.iter().any(|path| path == &ledger);
            if !ledger_touched || touched.iter().all(|path| path == &conflicts) {
                continue;
            }
            if !ledger.exists() {
                continue;
            }
            match SyncEngine::file_hash(&ledger) {
                Ok(hash) if engine.is_self_write(&ledger, &hash) => continue,
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        path = %ledger.display(),
                        code = err.code(),
                        error = %err.message(),
                        "repo-memory watcher could not hash the ledger"
                    );
                    continue;
                }
            }

            let engine = Arc::clone(&engine);
            let workspace = workspace.clone();
            let joined = tokio::task::spawn_blocking(move || {
                let result = engine.sync(&workspace, SyncDirection::Both, None);
                (workspace, result)
            })
            .await;
            match joined {
                Ok((workspace, Ok(report))) => {
                    tracing::info!(
                        workspace = %workspace.display(),
                        imported = report.imported,
                        exported = report.exported,
                        updated = report.updated,
                        conflicts = report.conflicts,
                        "repo memory synced from an external ledger edit"
                    );
                }
                Ok((workspace, Err(err))) => {
                    tracing::warn!(
                        workspace = %workspace.display(),
                        code = err.code(),
                        error = %err.message(),
                        "repo memory import failed"
                    );
                }
                Err(err) => {
                    tracing::warn!(error = %err, "repo memory import task panicked");
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::lockdown::McpLockdown;
    use crate::store::Store;
    use tempfile::TempDir;

    fn engine() -> (TempDir, Arc<SyncEngine>) {
        let dir = TempDir::new().expect("tempdir");
        let ws = std::fs::canonicalize(dir.path()).expect("canonical");
        let store = Arc::new(Store::open(&ws.join("t.db")).expect("store"));
        let engine = Arc::new(SyncEngine::new(store, Arc::new(McpLockdown::new())));
        (dir, engine)
    }

    #[tokio::test]
    async fn a_blocked_ledger_directory_disables_the_watcher_instead_of_panicking() {
        // `.temu-borg` is a regular file here, so create_dir_all must fail.
        let (dir, engine) = engine();
        std::fs::write(dir.path().join(".temu-borg"), "not a directory").expect("write");
        let handle = spawn_memory_watcher(engine, dir.path().to_path_buf());
        assert!(handle.is_none());
    }

    #[tokio::test]
    async fn the_watcher_starts_for_a_writable_workspace() {
        let (dir, engine) = engine();
        let handle = spawn_memory_watcher(engine, dir.path().to_path_buf());
        let handle = handle.expect("watcher starts");
        assert!(!handle.is_finished());
        assert!(dir.path().join(".temu-borg").is_dir());
        handle.abort();
    }
}
