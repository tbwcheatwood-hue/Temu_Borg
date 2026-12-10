//! Bidirectional sync engine: SQLite <-> `.temu-borg/memory.md` + `AGENTS.md`.
//!
//! Export writes the ledger atomically and remembers the hash of every file it
//! wrote; import matches entries by id, adopts untagged entries, and turns a
//! double edit (file and SQLite both moved since the last export) into a
//! preserved conflict instead of a silent overwrite.

use super::{
    agents_md, agents_path, codec, jail, ledger_path, memory_id_for, now_ms, MemoryKind,
    SyncConfigPatch, SyncDirection, SyncError, SyncReport, SyncState, SyncStatus,
};
use crate::mcp::lockdown::{McpLockdown, LOCKDOWN_EXIT_CODE};
use crate::store::{MemoryRecord, Store};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Upper bound for one workspace listing. Larger than any realistic ledger.
const MAX_ROWS: usize = 100_000;

/// Owns every repo-memory read and write for the active workspaces.
pub struct SyncEngine {
    store: Arc<Store>,
    lockdown: Arc<McpLockdown>,
    /// SHA-256 of the bytes the daemon last wrote, per file.
    written: Mutex<HashMap<PathBuf, String>>,
}

impl SyncEngine {
    pub fn new(store: Arc<Store>, lockdown: Arc<McpLockdown>) -> Self {
        Self {
            store,
            lockdown,
            written: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_locked(&self) -> bool {
        self.lockdown.is_engaged()
    }

    /// SHA-256 of a file's current bytes.
    pub fn file_hash(path: &Path) -> Result<String, SyncError> {
        let bytes = std::fs::read(path)?;
        Ok(sha256_hex(&bytes))
    }

    /// Hash the file, remember it as a daemon write, and return the hash.
    pub fn record_written(&self, path: &Path) -> Result<String, SyncError> {
        let hash = Self::file_hash(path)?;
        if let Ok(mut map) = self.written.lock() {
            map.insert(path.to_path_buf(), hash.clone());
        }
        Ok(hash)
    }

    pub fn is_self_write(&self, path: &Path, hash: &str) -> bool {
        self.written
            .lock()
            .map(|map| map.get(path).map(String::as_str) == Some(hash))
            .unwrap_or(false)
    }

    /// Report the workspace state without touching a file.
    pub fn status(&self, workspace: &Path) -> Result<SyncStatus, SyncError> {
        let ws = canonical(workspace)?;
        let ws_str = path_str(&ws);
        let config = self.store.memory_sync_config(&ws_str)?;
        let (rows, _) = self.store.list_workspace_memories(&ws_str, MAX_ROWS, 0)?;
        let pending = rows.iter().filter(|row| is_pending(row)).count();
        let ledger = ledger_path(&ws);
        let state = if self.lockdown.is_engaged() && pending > 0 {
            SyncState::Locked
        } else if config.conflict_count > 0 {
            SyncState::Conflict
        } else if pending > 0 {
            SyncState::Dirty
        } else if !ledger.exists() && rows.is_empty() {
            SyncState::Uninitialized
        } else {
            SyncState::Synced
        };
        Ok(SyncStatus {
            state,
            last_synced_at: config.last_synced_at,
            pending_exports: pending,
            conflict_count: config.conflict_count.max(0) as usize,
            agents_md_enabled: config.agents_md_enabled,
            auto_sync_enabled: config.auto_sync_enabled,
            ledger_path: path_str(&ledger),
            agents_md_path: path_str(&agents_path(&ws)),
        })
    }

    /// Manual or background sync. File-writing directions obey the lockdown.
    pub fn sync(
        &self,
        workspace: &Path,
        direction: SyncDirection,
        include_agents_md: Option<bool>,
    ) -> Result<SyncReport, SyncError> {
        let ws = canonical(workspace)?;
        if direction.writes_files() && self.lockdown.is_engaged() {
            return Err(SyncError::Locked);
        }
        let ws_str = path_str(&ws);
        let config = self.store.memory_sync_config(&ws_str)?;
        let agents = include_agents_md.unwrap_or(config.agents_md_enabled);
        let mut report = SyncReport::default();

        if matches!(direction, SyncDirection::Import | SyncDirection::Both) {
            let re_export = !direction.writes_files();
            self.run_import(&ws, &ws_str, &mut report, re_export)?;
        }
        if matches!(direction, SyncDirection::Export | SyncDirection::Both) {
            self.run_export(&ws, &ws_str, &mut report, agents)?;
        }

        let conflicts = report.conflicts as i64;
        let mut config = self.store.memory_sync_config(&ws_str)?;
        let now = now_ms();
        config.last_synced_at = Some(now);
        // A file-writing run rewrites every row from SQLite, so nothing stays
        // outstanding once it finishes; the conflict log keeps the history.
        // An import-only run reports what it just found.
        config.conflict_count = if direction.writes_files() { 0 } else { conflicts };
        config.state = if config.conflict_count > 0 {
            SyncState::Conflict.as_str()
        } else {
            SyncState::Synced.as_str()
        }
        .to_string();
        self.store.set_memory_sync_config(&config)?;

        report.state = SyncState::parse(&config.state).into();
        report.ledger_path = Some(path_str(&ledger_path(&ws)));
        report.agents_md_path = Some(path_str(&agents_path(&ws)));
        Ok(report)
    }

    /// Background trigger: never an error, so a housekeeping tick cannot fail.
    pub fn export_if_idle(&self, workspace: &Path) -> Result<SyncReport, SyncError> {
        let ws = canonical(workspace)?;
        if self.lockdown.is_engaged() {
            let config = self.store.memory_sync_config(&path_str(&ws))?;
            return Ok(SyncReport {
                skipped: true,
                reason: Some(format!(
                    "read-only MCP lockdown is engaged ({LOCKDOWN_EXIT_CODE}); repo memory was not written"
                )),
                state: Some(SyncState::Locked),
                ledger_path: Some(path_str(&ledger_path(&ws))),
                agents_md_path: Some(path_str(&agents_path(&ws))),
                conflicts: config.conflict_count.max(0) as usize,
                ..SyncReport::default()
            });
        }
        self.sync(&ws, SyncDirection::Export, None)
    }

    /// Mark a workspace dirty. Cheap and synchronous: no file is written here.
    pub fn note_memory_change(&self, workspace: &Path) {
        let Ok(ws) = canonical(workspace) else {
            return;
        };
        let ws_str = path_str(&ws);
        let Ok(mut config) = self.store.memory_sync_config(&ws_str) else {
            return;
        };
        if config.state == SyncState::Conflict.as_str() {
            return;
        }
        config.state = SyncState::Dirty.as_str().to_string();
        let _ = self.store.set_memory_sync_config(&config);
    }

    pub fn set_config(
        &self,
        workspace: &Path,
        patch: &SyncConfigPatch,
    ) -> Result<SyncStatus, SyncError> {
        let ws = canonical(workspace)?;
        let ws_str = path_str(&ws);
        let mut config = self.store.memory_sync_config(&ws_str)?;
        if let Some(auto) = patch.auto_sync_enabled {
            config.auto_sync_enabled = auto;
        }
        if let Some(agents) = patch.agents_md_enabled {
            config.agents_md_enabled = agents;
        }
        self.store.set_memory_sync_config(&config)?;
        self.status(&ws)
    }

    // ---- internals ----

    fn run_import(
        &self,
        ws: &Path,
        ws_str: &str,
        report: &mut SyncReport,
        re_export: bool,
    ) -> Result<(), SyncError> {
        let path = ledger_path(ws);
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Ok(());
        };
        let entries = codec::parse_ledger(&text)?;
        let (rows, _) = self.store.list_workspace_memories(ws_str, MAX_ROWS, 0)?;
        let known: HashMap<&str, &MemoryRecord> =
            rows.iter().map(|row| (row.id.as_str(), row)).collect();
        let now = now_ms();
        let mut adopted: Vec<String> = Vec::new();

        for entry in &entries {
            let Some(title) = non_empty(&entry.title) else {
                continue;
            };
            let tags = entry.tags.clone();
            let file_hash = MemoryRecord::compute_content_hash(
                entry.kind.as_str(),
                &title,
                &entry.body,
                &tags,
            );
            let existing = entry
                .id
                .as_deref()
                .and_then(|id| known.get(id).copied());

            let Some(row) = existing else {
                let id = entry
                    .id
                    .clone()
                    .filter(|id| !id.trim().is_empty())
                    .unwrap_or_else(|| memory_id_for(ws_str, &title));
                if let Some(current) = self.store.get_memory(&id)? {
                    // Same id but the row is outside this workspace: keep it.
                    let _ = current;
                    continue;
                }
                let record = MemoryRecord {
                    id: id.clone(),
                    workspace: ws_str.to_string(),
                    kind: entry.kind.as_str().to_string(),
                    title,
                    body: entry.body.trim_end().to_string(),
                    tags,
                    pinned: entry.pinned || entry.kind == MemoryKind::Pinned,
                    content_hash: file_hash,
                    last_synced_hash: None,
                    last_synced_at: None,
                    sync_source: "file".into(),
                    created_at: now,
                    updated_at: now,
                };
                self.store.upsert_memory(&record)?;
                adopted.push(id);
                report.imported += 1;
                continue;
            };

            if file_hash == row.content_hash {
                continue;
            }
            let sqlite_untouched =
                row.last_synced_hash.as_deref() == Some(row.content_hash.as_str());
            if sqlite_untouched {
                let mut updated = row.clone();
                updated.kind = entry.kind.as_str().to_string();
                updated.title = title;
                updated.body = entry.body.trim_end().to_string();
                updated.tags = tags;
                updated.pinned = entry.pinned || entry.kind == MemoryKind::Pinned;
                updated.content_hash = file_hash;
                updated.sync_source = "file".into();
                updated.updated_at = now;
                self.store.upsert_memory(&updated)?;
                report.updated += 1;
            } else {
                self.append_conflict(ws, row, entry, &file_hash)?;
                report.conflicts += 1;
            }
        }

        // Re-export so file-only entries carry their new id and hash. Skipped
        // under lockdown: import itself changes no file the operator did not.
        if re_export && !self.lockdown.is_engaged() {
            self.write_ledger(ws, ws_str, report)?;
        }
        let _ = adopted;
        Ok(())
    }

    fn run_export(
        &self,
        ws: &Path,
        ws_str: &str,
        report: &mut SyncReport,
        include_agents: bool,
    ) -> Result<(), SyncError> {
        self.write_ledger(ws, ws_str, report)?;
        if include_agents {
            let (rows, _) = self.store.list_workspace_memories(ws_str, MAX_ROWS, 0)?;
            let path = agents_path(ws);
            let jailed = jail::resolve_inside(ws, super::AGENTS_FILE)?;
            let existing = std::fs::read_to_string(&jailed).unwrap_or_default();
            let digest = agents_md::render_digest(ws_str, &rows);
            let next = agents_md::upsert_block(&existing, &digest)?;
            atomic_write(&jailed, &next)?;
            let _ = self.record_written(&path)?;
            report.agents_md_path = Some(path_str(&path));
        }
        Ok(())
    }

    /// Render every workspace row into the ledger and remember each hash.
    fn write_ledger(
        &self,
        ws: &Path,
        ws_str: &str,
        report: &mut SyncReport,
    ) -> Result<(), SyncError> {
        let jailed = jail::resolve_inside(ws, &format!("{}/{}", super::LEDGER_DIR, super::LEDGER_FILE))?;
        let (rows, _) = self.store.list_workspace_memories(ws_str, MAX_ROWS, 0)?;
        let text = codec::render_ledger(ws_str, &rows);
        atomic_write(&jailed, &text)?;
        self.record_written(&jailed)?;
        let now = now_ms();
        for row in &rows {
            self.store
                .mark_memory_synced(&row.id, &row.content_hash, now)?;
            report.exported += 1;
        }
        let config = self.store.memory_sync_config(ws_str)?;
        report.state = Some(SyncState::parse(&config.state));
        report.ledger_path = Some(path_str(&jailed));
        Ok(())
    }

    fn append_conflict(
        &self,
        ws: &Path,
        row: &MemoryRecord,
        entry: &codec::LedgerEntry,
        file_hash: &str,
    ) -> Result<(), SyncError> {
        let path = jail::resolve_inside(
            ws,
            &format!("{}/{}", super::LEDGER_DIR, super::CONFLICTS_FILE),
        )?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let stamp = chrono::Utc::now().to_rfc3339();
        let stored_hash: String = row.content_hash.chars().take(16).collect();
        let incoming_hash: String = file_hash.chars().take(16).collect();
        // One block per unresolved pair: a repeated import of the same file
        // edit must not grow the log on every run.
        let marker = format!(
            "<!-- temu-borg:conflict id=\"{}\" sqlite=\"{stored_hash}\" file=\"{incoming_hash}\" -->",
            row.id
        );
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        if existing.contains(&marker) {
            return Ok(());
        }
        let mut block = String::new();
        block.push_str(&format!(
            "## {stamp} — {} (`{}`)\n\n{marker}\n\n",
            row.title.trim(),
            row.id
        ));
        block.push_str(&format!(
            "Both sides changed since the last export. SQLite hash `{stored_hash}`, file hash `{incoming_hash}`. \
             The SQLite version stayed active; the file edit is preserved below.\n\n"
        ));
        block.push_str("### Stored in SQLite\n\n");
        block.push_str(row.body.trim_end());
        block.push_str("\n\n### Edited in .temu-borg/memory.md\n\n");
        block.push_str(entry.body.trim_end());
        block.push_str("\n\n---\n\n");

        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        file.write_all(block.as_bytes())?;
        file.flush()?;
        Ok(())
    }
}

/// Rows whose stored content is not the content the ledger last received.
fn is_pending(row: &MemoryRecord) -> bool {
    row.last_synced_hash.as_deref() != Some(row.content_hash.as_str())
}

fn canonical(workspace: &Path) -> Result<PathBuf, SyncError> {
    jail::canonical_workspace(&workspace.to_string_lossy())
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Sibling temp file + rename, UTF-8, `\n` endings.
fn atomic_write(path: &Path, content: &str) -> Result<(), SyncError> {
    let parent = path.parent().ok_or_else(|| SyncError::Invalid {
        detail: format!("{} has no parent directory", path.display()),
    })?;
    std::fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| SyncError::Invalid {
            detail: format!("{} has no file name", path.display()),
        })?;
    let temp = parent.join(format!(".{name}.tmp.{}", std::process::id()));
    let body = content.replace("\r\n", "\n").replace('\r', "\n");
    std::fs::write(&temp, body.as_bytes())?;
    if std::fs::rename(&temp, path).is_ok() {
        return Ok(());
    }
    // Windows cannot replace an existing file with rename.
    if path.exists() {
        std::fs::remove_file(path)?;
        std::fs::rename(&temp, path)?;
        return Ok(());
    }
    let _ = std::fs::remove_file(&temp);
    Err(SyncError::Io {
        detail: format!("cannot replace {}", path.display()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo_memory::conflicts_path;
    use crate::store::MemoryRecord;
    use tempfile::TempDir;

    struct Harness {
        _dir: TempDir,
        ws: PathBuf,
        store: Arc<Store>,
        lockdown: Arc<McpLockdown>,
        engine: Arc<SyncEngine>,
    }

    fn harness() -> Harness {
        let dir = TempDir::new().expect("tempdir");
        let ws = std::fs::canonicalize(dir.path()).expect("canonical");
        let store = Arc::new(Store::open(&ws.join("test.db")).expect("store"));
        let lockdown = Arc::new(McpLockdown::new());
        let engine = Arc::new(SyncEngine::new(Arc::clone(&store), Arc::clone(&lockdown)));
        Harness {
            _dir: dir,
            ws,
            store,
            lockdown,
            engine,
        }
    }

    fn memory(ws: &Path, id: &str, kind: &str, title: &str, body: &str) -> MemoryRecord {
        let tags = vec!["rule".to_string()];
        MemoryRecord {
            id: id.into(),
            workspace: ws.to_string_lossy().into_owned(),
            kind: kind.into(),
            title: title.into(),
            body: body.into(),
            content_hash: MemoryRecord::compute_content_hash(kind, title, body, &tags),
            tags,
            pinned: false,
            last_synced_hash: None,
            last_synced_at: None,
            sync_source: "api".into(),
            created_at: 1,
            updated_at: 1,
        }
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).expect("read")
    }

    #[test]
    fn export_writes_the_ledger_and_marks_every_row_synced() {
        let h = harness();
        let row = memory(&h.ws, "m1", "procedural", "Run the gate", "cargo test --workspace");
        h.store.upsert_memory(&row).expect("insert");

        let before = h.engine.status(&h.ws).expect("status");
        assert_eq!(before.state, SyncState::Dirty);
        assert_eq!(before.pending_exports, 1);

        let report = h
            .engine
            .sync(&h.ws, SyncDirection::Export, None)
            .expect("export");
        assert_eq!(report.exported, 1);
        assert_eq!(report.state, Some(SyncState::Synced));

        let ledger = ledger_path(&h.ws);
        assert!(ledger.exists(), "ledger must exist");
        let text = read(&ledger);
        assert!(text.contains("## Procedural"));
        assert!(text.contains("### Run the gate"));
        assert!(text.contains("id=\"m1\""));

        let stored = h.store.get_memory("m1").expect("get").expect("row");
        assert_eq!(stored.last_synced_hash.as_deref(), Some(row.content_hash.as_str()));

        let after = h.engine.status(&h.ws).expect("status");
        assert_eq!(after.state, SyncState::Synced);
        assert_eq!(after.pending_exports, 0);
        assert!(after.last_synced_at.is_some());
    }

    #[test]
    fn an_external_edit_of_a_tagged_entry_imports_and_is_searchable() {
        let h = harness();
        let row = memory(&h.ws, "m1", "semantic", "Router", "old body");
        h.store.upsert_memory(&row).expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");

        let ledger = ledger_path(&h.ws);
        let edited = read(&ledger).replace("old body", "needle from the file");
        std::fs::write(&ledger, edited).expect("external edit");

        let report = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(report.updated, 1, "{report:?}");

        let stored = h.store.get_memory("m1").expect("get").expect("row");
        assert_eq!(stored.body, "needle from the file");
        assert_eq!(stored.sync_source, "file");

        let hits = h
            .store
            .search_workspace_memories(&h.ws.to_string_lossy(), "needle", 10)
            .expect("fts");
        assert_eq!(hits.len(), 1, "FTS5 must find the imported body");
        assert_eq!(hits[0].id, "m1");
    }

    #[test]
    fn an_untagged_entry_is_adopted_and_re_exported_with_an_id() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "procedural", "Known", "body"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");

        let ledger = ledger_path(&h.ws);
        let mut text = read(&ledger);
        text.push_str("\n### Hand written rule\nAlways run clippy.\n");
        std::fs::write(&ledger, text).expect("hand edit");

        let report = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(report.imported, 1, "{report:?}");

        let (rows, total) = h
            .store
            .list_workspace_memories(&h.ws.to_string_lossy(), 100, 0)
            .expect("list");
        assert_eq!(total, 2);
        let adopted = rows
            .iter()
            .find(|row| row.title == "Hand written rule")
            .expect("adopted row");
        assert_eq!(adopted.sync_source, "file");
        assert_eq!(adopted.body, "Always run clippy.");

        // The id is written back, so the next import matches instead of duplicating.
        let text = read(&ledger);
        assert!(text.contains(&format!("id=\"{}\"", adopted.id)));
        let again = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(again.imported, 0);
        let (_, total_again) = h
            .store
            .list_workspace_memories(&h.ws.to_string_lossy(), 100, 0)
            .expect("list");
        assert_eq!(total_again, 2);
    }

    #[test]
    fn a_true_conflict_keeps_sqlite_and_appends_the_file_version() {
        let h = harness();
        let row = memory(&h.ws, "m1", "semantic", "Router", "sqlite side");
        h.store.upsert_memory(&row).expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");

        // File edit ...
        let ledger = ledger_path(&h.ws);
        let edited = read(&ledger).replace("sqlite side", "file side");
        std::fs::write(&ledger, edited).expect("file edit");

        // ... and a SQLite edit that the file has not seen yet.
        let mut newer = h.store.get_memory("m1").expect("get").expect("row");
        newer.body = "sqlite side, changed later".into();
        newer.content_hash =
            MemoryRecord::compute_content_hash(&newer.kind, &newer.title, &newer.body, &newer.tags);
        newer.updated_at = 5;
        h.store.upsert_memory(&newer).expect("update");

        let report = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(report.conflicts, 1, "{report:?}");
        assert_eq!(report.updated, 0);

        let stored = h.store.get_memory("m1").expect("get").expect("row");
        assert_eq!(stored.body, "sqlite side, changed later");

        let conflict_file = conflicts_path(&h.ws);
        assert!(conflict_file.exists(), "conflict log must exist");
        let log = read(&conflict_file);
        assert!(log.contains("file side"), "{log}");
        assert!(log.contains("sqlite side, changed later"), "{log}");
        assert!(log.contains("m1"));

        let config = h
            .store
            .memory_sync_config(&h.ws.to_string_lossy())
            .expect("config");
        assert_eq!(config.conflict_count, 1);
        let status = h.engine.status(&h.ws).expect("status");
        assert_eq!(status.state, SyncState::Conflict);
        assert_eq!(status.conflict_count, 1);
    }

    #[test]
    fn a_logged_conflict_clears_after_the_file_is_reexported() {
        let h = harness();
        let row = memory(&h.ws, "m1", "semantic", "Router", "sqlite side");
        h.store.upsert_memory(&row).expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");

        let ledger = ledger_path(&h.ws);
        std::fs::write(&ledger, read(&ledger).replace("sqlite side", "file side"))
            .expect("file edit");
        let mut newer = h.store.get_memory("m1").expect("get").expect("row");
        newer.body = "sqlite side, later".into();
        newer.content_hash =
            MemoryRecord::compute_content_hash(&newer.kind, &newer.title, &newer.body, &newer.tags);
        h.store.upsert_memory(&newer).expect("update");

        let first = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(first.conflicts, 1, "{first:?}");
        assert_eq!(h.engine.status(&h.ws).expect("status").conflict_count, 1);

        // The import re-exported the database side, so the next run is clean and
        // the pill must leave `Conflict`.
        let second = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(second.conflicts, 0, "{second:?}");
        let status = h.engine.status(&h.ws).expect("status");
        assert_eq!(status.conflict_count, 0);
        assert_eq!(status.state, SyncState::Synced);

        // The history stays on disk, exactly once per conflicting pair.
        let log = read(&conflicts_path(&h.ws));
        assert_eq!(log.matches("<!-- temu-borg:conflict").count(), 1, "{log}");
        assert!(log.contains("file side"), "{log}");
        assert!(read(&ledger).contains("sqlite side, later"));
    }

    #[test]
    fn self_writes_are_recognised_by_hash() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "T", "B"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");

        let ledger = ledger_path(&h.ws);
        let hash = SyncEngine::file_hash(&ledger).expect("hash");
        assert!(h.engine.is_self_write(&ledger, &hash));
        assert!(!h.engine.is_self_write(&ledger, "deadbeef"));

        // A real external edit changes the hash, so the watcher sees it.
        let mut text = read(&ledger);
        text.push_str("\n### New\nbody\n");
        std::fs::write(&ledger, text).expect("edit");
        let changed = SyncEngine::file_hash(&ledger).expect("hash");
        assert_ne!(changed, hash);
        assert!(!h.engine.is_self_write(&ledger, &changed));

        // Re-recording the current bytes suppresses the next event.
        let recorded = h.engine.record_written(&ledger).expect("record");
        assert!(h.engine.is_self_write(&ledger, &recorded));
    }

    #[test]
    fn lockdown_refuses_file_writes_but_import_still_reads() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "T", "B"))
            .expect("insert");
        h.lockdown.set(true);

        let err = h
            .engine
            .sync(&h.ws, SyncDirection::Export, None)
            .expect_err("export must be refused");
        assert_eq!(err, SyncError::Locked);
        assert_eq!(err.status(), 423);
        assert!(!ledger_path(&h.ws).exists());

        let idle = h.engine.export_if_idle(&h.ws).expect("no error");
        assert!(idle.skipped);
        assert_eq!(idle.state, Some(SyncState::Locked));

        // Import is a read of the files; it needs no lockdown exemption.
        let report = h
            .engine
            .sync(&h.ws, SyncDirection::Import, None)
            .expect("import allowed");
        assert_eq!(report.imported, 0);

        h.lockdown.set(false);
        let ok = h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        assert_eq!(ok.exported, 1);
    }

    #[test]
    fn agents_md_gets_the_digest_and_keeps_human_text() {
        let h = harness();
        let human = "# AGENTS.md\n\nHand written rule. Keep it.\n";
        std::fs::write(agents_path(&h.ws), human).expect("write agents");
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "procedural", "Run tests", "cargo test"))
            .expect("insert");

        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        let text = read(&agents_path(&h.ws));
        assert!(text.starts_with(human), "human text must be untouched");
        assert!(text.contains(agents_md::START_MARKER));
        assert!(text.contains(agents_md::END_MARKER));
        assert!(text.contains("Run tests"));
        assert!(text.contains(".temu-borg/memory.md"));
    }

    #[test]
    fn malformed_agents_markers_abort_the_agents_write() {
        let h = harness();
        std::fs::write(
            agents_path(&h.ws),
            format!("{}\nonly the start\n", agents_md::START_MARKER),
        )
        .expect("write agents");
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "procedural", "T", "B"))
            .expect("insert");

        let err = h
            .engine
            .sync(&h.ws, SyncDirection::Export, None)
            .expect_err("must refuse");
        assert!(matches!(err, SyncError::MalformedAgentsMarkers { .. }));
        assert_eq!(err.status(), 409);
        // The human file is untouched, byte for byte.
        assert!(read(&agents_path(&h.ws)).contains("only the start"));
    }

    #[test]
    fn note_memory_change_marks_the_workspace_dirty_without_writing_files() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "T", "B"))
            .expect("insert");
        h.engine.note_memory_change(&h.ws);
        let config = h
            .store
            .memory_sync_config(&h.ws.to_string_lossy())
            .expect("config");
        assert_eq!(config.state, "dirty");
        assert!(!ledger_path(&h.ws).exists());
    }

    #[test]
    fn status_reports_uninitialized_on_a_fresh_workspace() {
        let h = harness();
        let status = h.engine.status(&h.ws).expect("status");
        assert_eq!(status.state, SyncState::Uninitialized);
        assert_eq!(status.pending_exports, 0);
        assert!(status.ledger_path.ends_with("memory.md"));
        assert!(status.agents_md_path.ends_with("AGENTS.md"));
    }

    #[test]
    fn config_patch_toggles_persist() {
        let h = harness();
        let status = h
            .engine
            .set_config(
                &h.ws,
                &SyncConfigPatch {
                    workspace: h.ws.to_string_lossy().into_owned(),
                    auto_sync_enabled: Some(false),
                    agents_md_enabled: Some(false),
                },
            )
            .expect("patch");
        assert!(!status.auto_sync_enabled);
        assert!(!status.agents_md_enabled);
        let again = h.engine.status(&h.ws).expect("status");
        assert!(!again.auto_sync_enabled);
    }

    #[test]
    fn both_direction_imports_then_exports() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "Known", "one"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        let ledger = ledger_path(&h.ws);
        let mut text = read(&ledger);
        text.push_str("\n### Imported\nadopted body\n");
        std::fs::write(&ledger, text).expect("edit");

        let report = h.engine.sync(&h.ws, SyncDirection::Both, None).expect("both");
        assert!(report.imported >= 1, "{report:?}");
        assert!(report.exported >= 2, "{report:?}");
        let text = read(&ledger);
        assert_eq!(text.matches("### Imported").count(), 1);
        assert!(text.contains("adopted body"));
    }

    #[test]
    fn a_non_directory_workspace_is_rejected() {
        let h = harness();
        let err = h
            .engine
            .status(&h.ws.join("AGENTS.md"))
            .expect_err("must reject");
        assert!(matches!(err, SyncError::UnknownWorkspace { .. }));
        assert_eq!(err.status(), 404);
    }

    #[test]
    fn atomic_write_leaves_no_temp_file() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "T", "B"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        let dir = h.ws.join(super::super::LEDGER_DIR);
        let temp_left: Vec<_> = std::fs::read_dir(&dir)
            .expect("dir")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(temp_left.is_empty(), "temp file left behind");
    }
}
