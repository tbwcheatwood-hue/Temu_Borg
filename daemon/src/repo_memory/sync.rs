//! Bidirectional sync engine: SQLite <-> `.temu-borg/memory.md` + `AGENTS.md`.
//!
//! Reconciliation is three-way, per entry:
//!
//! | SQLite vs base | file vs base | result |
//! | --- | --- | --- |
//! | unchanged | unchanged | nothing to do |
//! | changed | unchanged | leave it: the pending export owns this row |
//! | unchanged | changed | import the file version into SQLite |
//! | changed | changed, same content | no-op, record the shared base |
//! | changed | changed, different content | conflict: SQLite stays active, both versions go to `.temu-borg/memory.conflicts.md` |
//!
//! `base` is `last_synced_hash`, the content both sides last agreed on. `None`
//! means there is no common base yet, so identical content is adopted and
//! divergent content with the same id is a conflict, never a timestamp guess.
//!
//! Direction discipline: an import never writes a file. An untagged entry is
//! adopted and its portable id is written back by the next export. A missing
//! entry is never a delete; deletes are the explicit REST/MCP path, which
//! leaves a tombstone so a later edit is preserved as a delete-versus-edit
//! conflict instead of resurrecting the row.

use super::{
    agents_md, agents_path, codec, jail, ledger_path, memory_id_for, now_ms, MemoryKind,
    SyncConfigPatch, SyncDirection, SyncError, SyncReport, SyncState, SyncStatus,
};
use crate::mcp::lockdown::{McpLockdown, LOCKDOWN_EXIT_CODE};
use crate::store::{MemoryRecord, Store};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Upper bound for one workspace listing. Larger than any realistic ledger.
const MAX_ROWS: usize = 100_000;

/// Unique suffix for temp files, so two writers never share one.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A ledger entry kept alive during an export because it lost a conflict.
#[derive(Debug, Clone)]
struct ConflictSnapshot {
    id: String,
    kind: String,
    title: String,
    body: String,
    tags: Vec<String>,
    pinned: bool,
}

/// Outcome of one guarded file replacement.
enum WriteOutcome {
    Written,
    /// The bytes on disk already equal the requested content.
    Unchanged,
    /// The target changed between read and replace; nothing was written.
    Concurrent,
}

/// Owns every repo-memory read and write for the active workspaces.
pub struct SyncEngine {
    store: Arc<Store>,
    lockdown: Arc<McpLockdown>,
    /// SHA-256 of the bytes the daemon last wrote, per file.
    written: Mutex<HashMap<PathBuf, String>>,
    /// One lock per workspace, so two syncs never interleave their writes.
    write_locks: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
    #[cfg(test)]
    fault: Mutex<Option<FaultPoint>>,
}

/// Interruption points used to prove recovery after a crash. Only a test can
/// arm one (see [`SyncEngine::fail_next_at`]); production builds never fire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FaultPoint {
    /// After an imported row is committed to SQLite, before the baseline moves.
    AfterDbMutation,
    /// After the ledger replacement, before baselines and the digest.
    AfterLedgerReplace,
    /// After the ledger, before `AGENTS.md` is written.
    BeforeDigest,
}

impl SyncEngine {
    pub fn new(store: Arc<Store>, lockdown: Arc<McpLockdown>) -> Self {
        Self {
            store,
            lockdown,
            written: Mutex::new(HashMap::new()),
            write_locks: Mutex::new(HashMap::new()),
            #[cfg(test)]
            fault: Mutex::new(None),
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
        // Pending file work (an edit, an addition, or an unreadable ledger) is
        // work too: status must not claim Synced while it waits for an import.
        let file_pending = ledger_has_pending_file_work(&ws, &rows);
        let ledger = ledger_path(&ws);
        let state = if self.lockdown.is_engaged() && pending > 0 {
            SyncState::Locked
        } else if config.conflict_count > 0 {
            SyncState::Conflict
        } else if pending > 0 || file_pending {
            SyncState::Dirty
        } else if config.state == SyncState::Dirty.as_str() {
            // A partial write (ledger done, digest skipped) stays dirty until a
            // later run completes it.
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
        let mut kept: Vec<ConflictSnapshot> = Vec::new();
        let import_ran = matches!(direction, SyncDirection::Import | SyncDirection::Both);

        if import_ran {
            kept = self.run_import(&ws, &ws_str, &mut report)?;
        }
        let mut wrote_something = false;
        if direction.writes_files() {
            // One writer per workspace: a background tick and a manual sync
            // must not interleave a read-modify-replace of the same ledger.
            let guard = self.workspace_lock(&ws);
            // A poisoned lock only means an earlier writer panicked; the file
            // state is still checked below, so keep going.
            let _held = guard.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            wrote_something = self.run_export(&ws, &ws_str, &mut report, agents, &kept)?;
        }

        let mut config = self.store.memory_sync_config(&ws_str)?;
        if import_ran {
            // Only an import that found the pair no longer divergent clears it.
            config.conflict_count = report.conflicts as i64;
        }
        if wrote_something {
            config.last_synced_at = Some(now_ms());
        }
        // State comes from this run's output, never from the flag a write set
        // before it. A partial or cancelled write stays dirty; rows that still
        // differ from the ledger keep it dirty; only a complete run is synced.
        let partial = report.reason.is_some() || report.skipped;
        let pending = self
            .store
            .list_workspace_memories(&ws_str, MAX_ROWS, 0)?
            .0
            .iter()
            .filter(|row| is_pending(row))
            .count();
        config.state = if config.conflict_count > 0 {
            SyncState::Conflict.as_str()
        } else if partial || pending > 0 {
            SyncState::Dirty.as_str()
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

    fn workspace_lock(&self, ws: &Path) -> Arc<Mutex<()>> {
        let mut locks = self
            .write_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            locks
                .entry(ws.to_path_buf())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// Three-way import. Never writes a file. Returns the conflicts it kept so
    /// the export can leave those ledger entries untouched.
    fn run_import(
        &self,
        ws: &Path,
        ws_str: &str,
        report: &mut SyncReport,
    ) -> Result<Vec<ConflictSnapshot>, SyncError> {
        let path = ledger_path(ws);
        let Ok(text) = std::fs::read_to_string(&path) else {
            // A missing ledger is ambiguous, never a delete request.
            return Ok(Vec::new());
        };
        let entries = codec::parse_ledger(&text)?;
        let (rows, _) = self.store.list_workspace_memories(ws_str, MAX_ROWS, 0)?;
        let known: HashMap<&str, &MemoryRecord> =
            rows.iter().map(|row| (row.id.as_str(), row)).collect();
        let now = now_ms();
        let mut kept: Vec<ConflictSnapshot> = Vec::new();

        for entry in &entries {
            let Some(title) = non_empty(&entry.title) else {
                continue;
            };
            let tags = entry.tags.clone();
            let file_hash =
                MemoryRecord::compute_content_hash(entry.kind.as_str(), &title, &entry.body, &tags);
            let body = entry.body.trim_end().to_string();

            let existing = entry
                .id
                .as_deref()
                .and_then(|id| known.get(id).copied());

            let Some(row) = existing else {
                // An id the store does not have could be new, adopted from a
                // peer, or deleted here. A tombstone answers that question.
                if let Some(id) = entry.id.as_deref()
                    && let Some(tomb) = self.store.tombstone(ws_str, id)?
                {
                    {
                        if file_hash != tomb.content_hash {
                            self.append_conflict(
                                ws,
                                id,
                                &tomb.title,
                                None,
                                &body,
                                &tomb.content_hash,
                                &file_hash,
                                ConflictKind::DeletedHere,
                            )?;
                            report.conflicts += 1;
                            kept.push(ConflictSnapshot {
                                id: id.to_string(),
                                kind: entry.kind.as_str().into(),
                                title: title.clone(),
                                body: body.clone(),
                                tags: tags.clone(),
                                pinned: entry.pinned || entry.kind == MemoryKind::Pinned,
                            });
                        }
                        continue;
                    }
                }
                if let Some(id) = entry.id.as_deref()
                    && self.store.get_memory(id)?.is_some()
                {
                    // Same id in another workspace: never touch it.
                    continue;
                }
                // A hand-written entry repeats its own title across runs; match
                // on title so an import-only run stays idempotent.
                if let Some(current) = self.store.find_workspace_memory_by_title(ws_str, &title)? {
                    if current.content_hash != file_hash {
                        self.append_conflict(
                            ws,
                            &current.id,
                            &current.title,
                            Some(&current.content_hash),
                            &body,
                            &current.content_hash,
                            &file_hash,
                            ConflictKind::DivergentSameTitle,
                        )?;
                        report.conflicts += 1;
                        kept.push(ConflictSnapshot {
                            id: current.id.clone(),
                            kind: entry.kind.as_str().into(),
                            title: title.clone(),
                            body: body.clone(),
                            tags: tags.clone(),
                            pinned: entry.pinned || entry.kind == MemoryKind::Pinned,
                        });
                    }
                    continue;
                }
                let id = entry
                    .id
                    .clone()
                    .filter(|id| !id.trim().is_empty())
                    .unwrap_or_else(|| memory_id_for(ws_str, &title));
                let record = MemoryRecord {
                    id,
                    workspace: ws_str.to_string(),
                    kind: entry.kind.as_str().to_string(),
                    title,
                    body,
                    tags,
                    pinned: entry.pinned || entry.kind == MemoryKind::Pinned,
                    content_hash: file_hash,
                    // No common base yet: the next export writes the portable id.
                    last_synced_hash: None,
                    last_synced_at: None,
                    sync_source: "file".into(),
                    created_at: now,
                    updated_at: now,
                };
                self.store.upsert_memory(&record)?;
                self.fault(FaultPoint::AfterDbMutation)?;
                report.imported += 1;
                continue;
            };

            let base = row.last_synced_hash.as_deref();
            let sqlite_changed = base != Some(row.content_hash.as_str());
            let file_changed = base != Some(file_hash.as_str());

            if !file_changed {
                // SQLite-only edit: the pending export owns this row.
                continue;
            }
            if file_hash == row.content_hash {
                // Both sides already agree; record the shared base.
                self.store.mark_memory_synced(&row.id, &row.content_hash, now)?;
                continue;
            }
            if !sqlite_changed {
                let mut updated = row.clone();
                updated.kind = entry.kind.as_str().to_string();
                updated.title = title;
                updated.body = body;
                updated.tags = tags;
                updated.pinned = entry.pinned || entry.kind == MemoryKind::Pinned;
                updated.content_hash = file_hash;
                updated.sync_source = "file".into();
                updated.updated_at = now;
                self.store.upsert_memory(&updated)?;
                self.fault(FaultPoint::AfterDbMutation)?;
                report.updated += 1;
                continue;
            }
            self.append_conflict(
                ws,
                &row.id,
                &row.title,
                Some(&row.content_hash),
                &body,
                &row.content_hash,
                &file_hash,
                ConflictKind::BothChanged,
            )?;
            report.conflicts += 1;
            kept.push(ConflictSnapshot {
                id: row.id.clone(),
                kind: entry.kind.as_str().into(),
                title,
                body,
                tags,
                pinned: entry.pinned || entry.kind == MemoryKind::Pinned,
            });
        }

        // A row whose id vanished from the ledger may be an interrupted save, so
        // it stays untouched. Deletes flow through the explicit path only.
        Ok(kept)
    }

    /// Render every workspace row into the ledger, then the digest.
    /// Returns true when a file was actually replaced.
    fn run_export(
        &self,
        ws: &Path,
        ws_str: &str,
        report: &mut SyncReport,
        include_agents: bool,
        kept: &[ConflictSnapshot],
    ) -> Result<bool, SyncError> {
        let wrote_ledger = self.write_ledger(ws, ws_str, report, kept)?;
        if !include_agents {
            return Ok(wrote_ledger);
        }
        match self.write_digest(ws, ws_str, report) {
            Ok(written) => Ok(wrote_ledger || written),
            Err(err) => {
                // The ledger is already on disk: that work stays. Only the
                // digest failed, so report a partial success, not a total one.
                report.reason = Some(format!(
                    "ledger written; AGENTS.md skipped: {}",
                    short(&err.message())
                ));
                report.state = Some(SyncState::Dirty);
                report.skipped = true;
                tracing::warn!(
                    workspace = %ws.display(),
                    code = err.code(),
                    error = %err.message(),
                    "repo memory digest write failed after the ledger was written"
                );
                Ok(wrote_ledger)
            }
        }
    }

    fn write_ledger(
        &self,
        ws: &Path,
        ws_str: &str,
        report: &mut SyncReport,
        kept: &[ConflictSnapshot],
    ) -> Result<bool, SyncError> {
        let jailed =
            jail::resolve_inside(ws, &format!("{}/{}", super::LEDGER_DIR, super::LEDGER_FILE))?;
        let (rows, _) = self.store.list_workspace_memories(ws_str, MAX_ROWS, 0)?;
        let config_before = self.store.memory_sync_config(ws_str)?;
        // One snapshot plans the whole export. Its bytes are also the exact
        // state the guarded replace expects; a later change cancels the write.
        let snapshot = read_ledger_snapshot(&jailed);
        let (entries, expected) = match &snapshot {
            LedgerSnapshot::Unreadable(reason) => {
                // A read or parse error is never an empty ledger: leave the file
                // alone and report what blocked the export.
                report.exported = 0;
                report.skipped = true;
                report.reason = Some(format!(
                    "{} left untouched: {reason}",
                    jailed.display()
                ));
                report.state = Some(SyncState::Dirty);
                return Ok(false);
            }
            LedgerSnapshot::Absent => (Vec::new(), None),
            LedgerSnapshot::Present { bytes, entries } => {
                (entries.clone(), Some(sha256_hex(bytes)))
            }
        };
        // Conflicts from an earlier run still apply: the file version stays in
        // the ledger until the two sides agree, even across a restart.
        let mut kept = kept.to_vec();
        let current_entries = entries.as_slice();
        for id in conflict_marker_ids(&super::conflicts_path(ws)) {
            if kept.iter().any(|entry| entry.id == id) {
                continue;
            }
            let Some(row) = rows.iter().find(|row| row.id == id) else {
                continue;
            };
            let Some(entry) = current_entries
                .iter()
                .find(|entry| entry.id.as_deref() == Some(id.as_str()))
            else {
                continue;
            };
            let file_hash = MemoryRecord::compute_content_hash(
                entry.kind.as_str(),
                &entry.title,
                &entry.body,
                &entry.tags,
            );
            if file_hash != row.content_hash {
                kept.push(ConflictSnapshot {
                    id: id.clone(),
                    kind: entry.kind.as_str().into(),
                    title: entry.title.clone(),
                    body: entry.body.trim_end().to_string(),
                    tags: entry.tags.clone(),
                    pinned: entry.pinned || entry.kind == MemoryKind::Pinned,
                });
            }
        }
        let kept_ids: HashSet<&str> = kept.iter().map(|entry| entry.id.as_str()).collect();
        // Export-only must never erase work that is waiting to be imported. A
        // changed entry, an untagged addition, or an id this workspace does not
        // own makes the merge uncertain: leave the whole ledger untouched.
        let pending_file = entries
            .iter()
            .filter(|entry| {
                !entry
                    .id
                    .as_deref()
                    .is_some_and(|id| kept_ids.contains(id))
            })
            .filter(|entry| ledger_entry_needs_import(entry, &rows))
            .count();
        if pending_file > 0 {
            report.exported = 0;
            report.skipped = true;
            report.reason = Some(format!(
                "{} has {pending_file} pending file change(s) or new entry(ies); left untouched until an import merges them",
                jailed.display()
            ));
            report.state = Some(SyncState::Dirty);
            return Ok(false);
        }
        // A ledger this workspace already synced but which is now missing is
        // rebuilt, and reported: it is not the same as a brand-new workspace.
        let previously_synced = config_before.last_synced_at.is_some()
            || rows.iter().any(|row| row.last_synced_hash.is_some());
        if matches!(snapshot, LedgerSnapshot::Absent) && previously_synced {
            report.reason = Some(format!(
                "{} was missing; rebuilt from SQLite",
                jailed.display()
            ));
        }
        // The file version of a conflicted entry is not erased: the ledger keeps
        // it until the operator resolves the pair.
        let render_rows: Vec<MemoryRecord> = rows
            .iter()
            .map(|row| match kept.iter().find(|entry| entry.id == row.id) {
                Some(entry) => MemoryRecord {
                    kind: entry.kind.clone(),
                    title: entry.title.clone(),
                    body: entry.body.clone(),
                    tags: entry.tags.clone(),
                    pinned: entry.pinned,
                    ..row.clone()
                },
                None => row.clone(),
            })
            .collect();
        let text = codec::render_ledger(ws_str, &render_rows);
        match replace_guarded(&jailed, &text, expected.as_deref())? {
            WriteOutcome::Concurrent => {
                report.skipped = true;
                report.reason = Some(format!(
                    "{} changed during export; nothing was written",
                    jailed.display()
                ));
                report.state = Some(SyncState::Dirty);
                return Ok(false);
            }
            WriteOutcome::Unchanged => {
                // Skip the no-op: no write, no mtime change, no baseline move.
                report.exported = 0;
                return Ok(false);
            }
            WriteOutcome::Written => {}
        }
        self.record_written(&jailed)?;
        self.fault(FaultPoint::AfterLedgerReplace)?;
        let now = now_ms();
        for row in &rows {
            if kept_ids.contains(row.id.as_str()) {
                // Baseline stays behind until the conflict is resolved.
                continue;
            }
            self.store.mark_memory_synced(&row.id, &row.content_hash, now)?;
        }
        let config = self.store.memory_sync_config(ws_str)?;
        report.state = Some(SyncState::parse(&config.state));
        report.ledger_path = Some(path_str(&jailed));
        report.exported = rows.len();
        Ok(true)
    }

    fn write_digest(
        &self,
        ws: &Path,
        ws_str: &str,
        report: &mut SyncReport,
    ) -> Result<bool, SyncError> {
        let jailed = jail::resolve_inside(ws, super::AGENTS_FILE)?;
        let existing_bytes = std::fs::read(&jailed).ok();
        let existing = existing_bytes
            .as_ref()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .unwrap_or_default();
        let expected = existing_bytes.as_ref().map(|bytes| sha256_hex(bytes));
        let mut config = self.store.memory_sync_config(ws_str)?;
        let generated = digest_block_hash(&existing);
        // Drift means a block is present and its body is not the one we wrote.
        // A file with no block (fresh workspace, or a person removed it) is not
        // drift: generating the block is exactly the job.
        if let Some(previous) = config.last_digest_hash.as_deref()
            && generated.as_deref().is_some_and(|current| current != previous)
        {
            // A person edited the managed block: report the drift and leave
            // their bytes alone.
            report.skipped = true;
            report.reason = Some(format!(
                "AGENTS.md digest changed by a person since the last write; kept as-is ({})",
                jailed.display()
            ));
            report.state = Some(SyncState::Dirty);
            return Ok(false);
        }
        let (rows, _) = self.store.list_workspace_memories(ws_str, MAX_ROWS, 0)?;
        let digest = agents_md::render_digest(ws_str, &rows);
        let next = agents_md::upsert_block(&existing, &digest)?;
        self.fault(FaultPoint::BeforeDigest)?;
        match replace_guarded(&jailed, &next, expected.as_deref())? {
            WriteOutcome::Concurrent => {
                report.skipped = true;
                report.reason = Some(format!(
                    "{} changed during export; nothing was written",
                    jailed.display()
                ));
                report.state = Some(SyncState::Dirty);
                return Ok(false);
            }
            WriteOutcome::Unchanged => {
                config.last_digest_hash = digest_block_hash(&next);
                self.store.set_memory_sync_config(&config)?;
                report.agents_md_path = Some(path_str(&jailed));
                return Ok(false);
            }
            WriteOutcome::Written => {}
        }
        self.record_written(&jailed)?;
        // The baseline for the digest moves only after the file is confirmed.
        config.last_digest_hash = digest_block_hash(&next);
        self.store.set_memory_sync_config(&config)?;
        report.agents_md_path = Some(path_str(&jailed));
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn append_conflict(
        &self,
        ws: &Path,
        id: &str,
        title: &str,
        sqlite_body: Option<&str>,
        file_body: &str,
        sqlite_hash: &str,
        file_hash: &str,
        kind: ConflictKind,
    ) -> Result<(), SyncError> {
        let path = jail::resolve_inside(
            ws,
            &format!("{}/{}", super::LEDGER_DIR, super::CONFLICTS_FILE),
        )?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let stored_hash = short(sqlite_hash);
        let incoming_hash = short(file_hash);
        let marker = format!(
            "<!-- temu-borg:conflict id=\"{id}\" sqlite=\"{stored_hash}\" file=\"{incoming_hash}\" -->"
        );
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        if existing.contains(&marker) {
            // Already recorded: a retry must not grow the log.
            return Ok(());
        }
        let stamp = chrono::Utc::now().to_rfc3339();
        let mut block = String::new();
        block.push_str(&format!("## {stamp} — {} (`{id}`)\n\n{marker}\n\n", title.trim()));
        block.push_str(&format!(
            "{} SQLite hash `{stored_hash}`, file hash `{incoming_hash}`. \
             The SQLite side stayed active; the file version is preserved below.\n\n",
            kind.explain()
        ));
        if let Some(body) = sqlite_body {
            block.push_str("### Stored in SQLite\n\n");
            block.push_str(body.trim_end());
            block.push_str("\n\n");
        }
        block.push_str("### Edited in .temu-borg/memory.md\n\n");
        block.push_str(file_body.trim_end());
        block.push_str("\n\n---\n\n");

        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        file.write_all(block.as_bytes())?;
        file.flush()?;
        Ok(())
    }

    /// Fire an injected failure once, in tests only.
    fn fault(&self, point: FaultPoint) -> Result<(), SyncError> {
        #[cfg(test)]
        {
            let mut slot = self.fault.lock().expect("fault lock poisoned");
            if slot.as_ref() == Some(&point) {
                *slot = None;
                return Err(SyncError::Io {
                    detail: format!("injected fault at {point:?}"),
                });
            }
        }
        #[cfg(not(test))]
        let _ = point;
        Ok(())
    }

    /// Arm a one-shot failure for the next sync, in tests only.
    #[cfg(test)]
    pub(crate) fn fail_next_at(&self, point: FaultPoint) {
        *self.fault.lock().expect("fault lock poisoned") = Some(point);
    }
}

/// Why a pair could not be reconciled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConflictKind {
    BothChanged,
    DeletedHere,
    DivergentSameTitle,
}

impl ConflictKind {
    fn explain(self) -> &'static str {
        match self {
            Self::BothChanged => "Both sides changed since the last confirmed sync.",
            Self::DeletedHere => {
                "The memory was deleted in SQLite, then edited in the ledger. The delete stands."
            }
            Self::DivergentSameTitle => {
                "An entry with this title already exists with different content."
            }
        }
    }
}

/// Rows whose stored content is not the content the ledger last received.
fn is_pending(row: &MemoryRecord) -> bool {
    row.last_synced_hash.as_deref() != Some(row.content_hash.as_str())
}

/// One read of the ledger, so an export plans from one snapshot only.
enum LedgerSnapshot {
    Absent,
    Present {
        bytes: Vec<u8>,
        entries: Vec<codec::LedgerEntry>,
    },
    /// Read or parse failed. Never treated as an empty ledger.
    Unreadable(String),
}

fn read_ledger_snapshot(path: &Path) -> LedgerSnapshot {
    match std::fs::read(path) {
        Ok(bytes) => match String::from_utf8(bytes.clone()) {
            Ok(text) => match codec::parse_ledger(&text) {
                Ok(entries) => LedgerSnapshot::Present { bytes, entries },
                Err(err) => {
                    LedgerSnapshot::Unreadable(format!("malformed ledger: {}", err.message()))
                }
            },
            Err(_) => LedgerSnapshot::Unreadable("ledger is not valid UTF-8".into()),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => LedgerSnapshot::Absent,
        Err(err) => LedgerSnapshot::Unreadable(format!("cannot read ledger: {err}")),
    }
}

/// True when this entry is not represented by the SQLite row and shared base.
/// Such an entry must be imported before an export may rewrite the ledger.
fn ledger_entry_needs_import(entry: &codec::LedgerEntry, rows: &[MemoryRecord]) -> bool {
    let Some(title) = non_empty(&entry.title) else {
        return true;
    };
    let file_hash =
        MemoryRecord::compute_content_hash(entry.kind.as_str(), &title, &entry.body, &entry.tags);
    let Some(id) = entry.id.as_deref() else {
        // An untagged entry just adopted by an import (same title and body, no
        // shared base yet) is safe: the export writes its portable id back.
        return match rows.iter().find(|row| row.title == title) {
            Some(row) => row.content_hash != file_hash || row.last_synced_hash.is_some(),
            None => true,
        };
    };
    let Some(row) = rows.iter().find(|row| row.id == id) else {
        return true;
    };
    if file_hash == row.content_hash {
        return false;
    }
    // A SQLite-only change leaves the file at the shared base; that is safe to
    // publish. Anything else is a pending file edit or a real divergence.
    row.last_synced_hash.as_deref() != Some(file_hash.as_str())
}

fn ledger_has_pending_file_work(ws: &Path, rows: &[MemoryRecord]) -> bool {
    match read_ledger_snapshot(&ledger_path(ws)) {
        LedgerSnapshot::Absent => false,
        LedgerSnapshot::Unreadable(_) => true,
        LedgerSnapshot::Present { entries, .. } => {
            let kept: HashSet<String> = conflict_marker_ids(&super::conflicts_path(ws))
                .into_iter()
                .collect();
            entries.iter().any(|entry| {
                !entry
                    .id
                    .as_deref()
                    .is_some_and(|id| kept.contains(id))
                    && ledger_entry_needs_import(entry, rows)
            })
        }
    }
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

fn short(hash: &str) -> String {
    hash.chars().take(16).collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Ids that have an unresolved record in `.temu-borg/memory.conflicts.md`.
fn conflict_marker_ids(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let needle = "<!-- temu-borg:conflict id=\"";
    let mut ids = Vec::new();
    let mut rest = text.as_str();
    while let Some(at) = rest.find(needle) {
        let after = &rest[at + needle.len()..];
        let Some(end) = after.find('"') else { break };
        let id = &after[..end];
        if !id.is_empty() && !ids.iter().any(|seen: &String| seen == id) {
            ids.push(id.to_string());
        }
        rest = &after[end..];
    }
    ids
}

/// Hash of the managed block, markers included. `None` when the block is absent
/// or malformed, which is exactly what a person removing it looks like.
fn digest_block_hash(text: &str) -> Option<String> {
    let start = text.find(agents_md::START_MARKER)?;
    let end = text.find(agents_md::END_MARKER)?;
    if end < start {
        return None;
    }
    Some(sha256_hex(
        &text.as_bytes()[start..end + agents_md::END_MARKER.len()],
    ))
}

/// Atomic replacement with a compare-and-swap on the target's current bytes.
///
/// The daemon cannot lock a file an external editor also writes. Instead it
/// re-hashes the target immediately before the rename: a change between the
/// render and the rename cancels the write and is reported, so a concurrent
/// save is never silently replaced. Editors that save by rename are seen the
/// same way as an in-place edit, because only the bytes matter.
fn replace_guarded(
    path: &Path,
    content: &str,
    expected_hash: Option<&str>,
) -> Result<WriteOutcome, SyncError> {
    // Generated content is LF already. Human text outside the managed markers
    // must keep its exact bytes, so nothing is normalized here.
    let new_bytes = content.as_bytes();
    if let Ok(current) = std::fs::read(path)
        && current == new_bytes
    {
        return Ok(WriteOutcome::Unchanged);
    }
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
    let serial = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(
        ".{name}.tmp.{}.{serial}",
        std::process::id()
    ));
    std::fs::write(&temp, new_bytes)?;
    if let Ok(mut file) = std::fs::OpenOptions::new().write(true).open(&temp) {
        let _ = file.flush();
        let _ = file.sync_all();
    }
    // Recheck: the render happens before the write, so a save that landed in
    // between must win.
    let current = std::fs::read(path).ok().map(|bytes| sha256_hex(&bytes));
    if expected_hash != current.as_deref() {
        let _ = std::fs::remove_file(&temp);
        return Ok(WriteOutcome::Concurrent);
    }
    if std::fs::rename(&temp, path).is_ok() {
        return Ok(WriteOutcome::Written);
    }
    // Windows cannot replace an existing file with rename.
    if path.exists() {
        std::fs::remove_file(path)?;
        std::fs::rename(&temp, path)?;
        return Ok(WriteOutcome::Written);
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
    use tempfile::TempDir;

    struct Harness {
        _dir: TempDir,
        ws: PathBuf,
        db: PathBuf,
        store: Arc<Store>,
        lockdown: Arc<McpLockdown>,
        engine: Arc<SyncEngine>,
    }

    fn harness() -> Harness {
        let dir = TempDir::new().expect("tempdir");
        let ws = std::fs::canonicalize(dir.path()).expect("canonical");
        let db = ws.join("test.db");
        let store = Arc::new(Store::open(&db).expect("store"));
        let lockdown = Arc::new(McpLockdown::new());
        let engine = Arc::new(SyncEngine::new(Arc::clone(&store), Arc::clone(&lockdown)));
        Harness {
            _dir: dir,
            ws,
            db,
            store,
            lockdown,
            engine,
        }
    }

    /// A fresh engine on a second connection: proves recovery needs no memory.
    fn restart(h: &Harness) -> Arc<SyncEngine> {
        let store = Arc::new(Store::open(&h.db).expect("reopen store"));
        Arc::new(SyncEngine::new(store, Arc::clone(&h.lockdown)))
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

    fn ws_str(h: &Harness) -> String {
        h.ws.to_string_lossy().into_owned()
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).expect("read")
    }

    fn total(h: &Harness) -> usize {
        h.store
            .list_workspace_memories(&ws_str(h), MAX_ROWS, 0)
            .expect("list")
            .1
    }

    fn patch_body(h: &Harness, id: &str, body: &str) {
        let mut row = h.store.get_memory(id).expect("get").expect("row");
        row.body = body.into();
        row.content_hash =
            MemoryRecord::compute_content_hash(&row.kind, &row.title, &row.body, &row.tags);
        h.store.upsert_memory(&row).expect("update");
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

        let text = read(&ledger_path(&h.ws));
        assert!(text.contains("### Run the gate"), "{text}");
        assert!(h.engine.status(&h.ws).expect("status").last_synced_at.is_some());
        let stored = h.store.get_memory("m1").expect("get").expect("row");
        assert_eq!(
            stored.last_synced_hash.as_deref(),
            Some(row.content_hash.as_str())
        );
    }

    #[test]
    fn an_external_edit_of_a_tagged_entry_imports_and_is_searchable() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "Router", "old body"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");

        let ledger = ledger_path(&h.ws);
        std::fs::write(&ledger, read(&ledger).replace("old body", "needle from the file"))
            .expect("external edit");

        let report = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(report.updated, 1, "{report:?}");
        let stored = h.store.get_memory("m1").expect("get").expect("row");
        assert_eq!(stored.body, "needle from the file");
        assert_eq!(stored.sync_source, "file");

        let hits = h
            .store
            .search_workspace_memories(&ws_str(&h), "needle", 10)
            .expect("fts");
        assert_eq!(hits.len(), 1, "FTS5 must find the imported body");
    }

    #[test]
    fn import_only_never_rewrites_a_file_and_stays_idempotent() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "procedural", "Known", "body"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");

        let ledger = ledger_path(&h.ws);
        let mut text = read(&ledger);
        text.push_str("\n### Hand written rule\nAlways run clippy.\n");
        std::fs::write(&ledger, &text).expect("hand edit");

        let first = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(first.imported, 1, "{first:?}");
        // Import-only is read-only on disk: the id is written back by an export.
        assert_eq!(read(&ledger), text, "the import must not rewrite the ledger");
        assert_eq!(total(&h), 2);

        let second = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(second.imported, 0, "{second:?}");
        assert_eq!(total(&h), 2, "repeated import must not duplicate rows");

        // The next authorized write carries the portable id.
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        let adopted = h
            .store
            .find_workspace_memory_by_title(&ws_str(&h), "Hand written rule")
            .expect("find")
            .expect("adopted");
        assert!(read(&ledger).contains(&format!("id=\"{}\"", adopted.id)));
    }

    #[test]
    fn an_export_reports_synced_and_keeps_crlf_human_bytes() {
        let h = harness();
        let original: &[u8] = b"A notes\r\nline two";
        let agents = h.ws.join("AGENTS.md");
        std::fs::write(&agents, original).expect("seed agents");
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "procedural", "Build", "cargo build"))
            .expect("insert");
        // Mark the workspace dirty first: a confirmed export must clear it.
        h.engine.note_memory_change(&h.ws);

        let report = h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        assert_eq!(report.conflicts, 0, "{report:?}");
        assert_eq!(report.state, Some(SyncState::Synced), "{report:?}");
        assert_eq!(h.engine.status(&h.ws).expect("status").state, SyncState::Synced);

        let bytes = std::fs::read(&agents).expect("agents");
        assert!(
            bytes.starts_with(original),
            "human bytes changed: {:?}",
            &bytes[..original.len().min(bytes.len())]
        );
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("temu-borg:memory:start"));
    }

    #[test]
    fn a_fresh_file_regenerates_even_with_a_stale_digest_baseline() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "procedural", "Build", "cargo build"))
            .expect("insert");
        // Simulate a workspace directory that was deleted and recreated under
        // the same path: the database still carries the old digest baseline.
        let mut config = h.store.memory_sync_config(&ws_str(&h)).expect("config");
        config.last_digest_hash = Some("0".repeat(64));
        h.store.set_memory_sync_config(&config).expect("save config");
        std::fs::write(h.ws.join("AGENTS.md"), "# fresh\n").expect("seed");

        let report = h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        assert_eq!(report.reason, None, "{report:?}");
        assert_eq!(report.state, Some(SyncState::Synced), "{report:?}");
        let text = read(&h.ws.join("AGENTS.md"));
        assert!(text.starts_with("# fresh\n"));
        assert!(text.contains("temu-borg:memory:start"));
    }

    #[test]
    fn a_sqlite_only_edit_is_not_a_conflict() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "Router", "first"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        patch_body(&h, "m1", "changed only in sqlite");

        let report = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(report.conflicts, 0, "{report:?}");
        assert_eq!(report.updated, 0, "{report:?}");
        let stored = h.store.get_memory("m1").expect("get").expect("row");
        assert_eq!(stored.body, "changed only in sqlite");
        // The pending export still owns the row.
        assert!(h.engine.status(&h.ws).expect("status").pending_exports >= 1);
    }

    #[test]
    fn export_only_keeps_a_pending_ledger_edit() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "procedural", "Build", "cargo build"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");

        let ledger = ledger_path(&h.ws);
        let edited = read(&ledger).replace("cargo build", "cargo build --release");
        std::fs::write(&ledger, &edited).expect("human edit");

        let report = h
            .engine
            .sync(&h.ws, SyncDirection::Export, None)
            .expect("export-only");
        assert!(report.skipped, "{report:?}");
        assert!(
            report
                .reason
                .as_deref()
                .unwrap_or_default()
                .contains("left untouched"),
            "{report:?}"
        );
        assert_eq!(report.imported, 0, "export must not import");
        assert_eq!(read(&ledger), edited, "the pending edit must survive byte-for-byte");
        let stored = h.store.get_memory("m1").expect("get").expect("row");
        assert_eq!(stored.body, "cargo build", "SQLite is unchanged by an export");
        let status = h.engine.status(&h.ws).expect("status");
        assert_eq!(status.state, SyncState::Dirty, "{status:?}");
    }

    #[test]
    fn export_only_keeps_an_untagged_addition() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "procedural", "Build", "cargo build"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");

        let ledger = ledger_path(&h.ws);
        let mut edited = read(&ledger);
        edited.push_str("\n### Hand written addition\nKeep the notes short.\n");
        std::fs::write(&ledger, &edited).expect("hand addition");

        let report = h
            .engine
            .sync(&h.ws, SyncDirection::Export, None)
            .expect("export-only");
        assert!(report.skipped, "{report:?}");
        assert_eq!(read(&ledger), edited);
        assert_eq!(total(&h), 1, "export must not adopt the addition");
        assert_eq!(h.engine.status(&h.ws).expect("status").state, SyncState::Dirty);
    }

    #[test]
    fn export_only_leaves_a_malformed_ledger_untouched() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "Router", "body"))
            .expect("insert");
        let ledger = ledger_path(&h.ws);
        std::fs::create_dir_all(ledger.parent().unwrap()).expect("dir");
        let damaged = "<!-- temu-borg:entry id=\"m1\" kind=\"semantic\"\nno close";
        std::fs::write(&ledger, damaged).expect("damaged ledger");

        let report = h
            .engine
            .sync(&h.ws, SyncDirection::Export, None)
            .expect("export-only");
        assert!(report.skipped, "{report:?}");
        assert!(
            report
                .reason
                .as_deref()
                .unwrap_or_default()
                .contains("malformed ledger"),
            "{report:?}"
        );
        assert_eq!(read(&ledger), damaged, "a damaged file is never replaced");
        assert_eq!(total(&h), 1);
        assert_eq!(h.engine.status(&h.ws).expect("status").state, SyncState::Dirty);
    }

    #[test]
    fn a_missing_synced_ledger_is_rebuilt_and_reported() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "Router", "body"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        std::fs::remove_file(ledger_path(&h.ws)).expect("remove ledger");

        let report = h
            .engine
            .sync(&h.ws, SyncDirection::Export, None)
            .expect("export-only");
        assert!(
            report
                .reason
                .as_deref()
                .unwrap_or_default()
                .contains("rebuilt"),
            "{report:?}"
        );
        assert!(ledger_path(&h.ws).exists());
        assert_eq!(report.state, Some(SyncState::Dirty));

        let next = h
            .engine
            .sync(&h.ws, SyncDirection::Export, None)
            .expect("export-only");
        assert_eq!(next.state, Some(SyncState::Synced), "{next:?}");
    }

    #[test]
    fn an_ordinary_sqlite_only_update_still_exports() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "Router", "first"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        patch_body(&h, "m1", "changed only in sqlite");

        let report = h
            .engine
            .sync(&h.ws, SyncDirection::Export, None)
            .expect("export-only");
        assert!(!report.skipped, "{report:?}");
        assert!(read(&ledger_path(&h.ws)).contains("changed only in sqlite"));
        assert_eq!(report.state, Some(SyncState::Synced), "{report:?}");
    }

    #[test]
    fn identical_edits_on_both_sides_record_the_shared_base() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "Router", "first"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");

        let ledger = ledger_path(&h.ws);
        std::fs::write(&ledger, read(&ledger).replace("first", "same new text"))
            .expect("edit");
        patch_body(&h, "m1", "same new text");

        let report = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(report.conflicts, 0, "{report:?}");
        let stored = h.store.get_memory("m1").expect("get").expect("row");
        assert_eq!(
            stored.last_synced_hash.as_deref(),
            Some(stored.content_hash.as_str())
        );
        assert_eq!(h.engine.status(&h.ws).expect("status").pending_exports, 0);
    }

    #[test]
    fn a_true_conflict_keeps_sqlite_and_the_file_version_survives_an_export() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "Router", "sqlite side"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");

        let ledger = ledger_path(&h.ws);
        std::fs::write(&ledger, read(&ledger).replace("sqlite side", "file side"))
            .expect("file edit");
        patch_body(&h, "m1", "sqlite side, changed later");

        let first = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(first.conflicts, 1, "{first:?}");
        assert_eq!(first.updated, 0);
        assert_eq!(
            h.store.get_memory("m1").expect("get").expect("row").body,
            "sqlite side, changed later"
        );

        // A retry does not grow the log.
        let again = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(again.conflicts, 1, "{again:?}");
        let log = read(&conflicts_path(&h.ws));
        assert_eq!(log.matches("<!-- temu-borg:conflict").count(), 1, "{log}");
        assert!(log.contains("file side"), "{log}");

        // The export must not erase the external edit from the ledger ...
        let exported = h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        assert_eq!(exported.conflicts, 0, "{exported:?}");
        let ledger_text = read(&ledger);
        assert!(ledger_text.contains("file side"), "{ledger_text}");
        assert_eq!(
            h.engine.status(&h.ws).expect("status").state,
            SyncState::Conflict
        );

        // ... and the conflict clears only once the two sides agree.
        std::fs::write(
            &ledger,
            read(&ledger).replace("file side", "sqlite side, changed later"),
        )
        .expect("reconcile");
        let resolved = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(resolved.conflicts, 0, "{resolved:?}");
        let status = h.engine.status(&h.ws).expect("status");
        assert_eq!(status.conflict_count, 0);
        assert_eq!(status.state, SyncState::Synced);
    }

    #[test]
    fn a_delete_versus_edit_keeps_the_delete_and_the_edited_text() {
        let h = harness();
        let row = memory(&h.ws, "m1", "semantic", "Router", "deleted soon");
        h.store.upsert_memory(&row).expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");

        let stored = h.store.get_memory("m1").expect("get").expect("row");
        h.store.delete_memory("m1").expect("delete");
        h.store.record_tombstone(&stored).expect("tombstone");

        let ledger = ledger_path(&h.ws);
        std::fs::write(&ledger, read(&ledger).replace("deleted soon", "edited after delete"))
            .expect("edit");

        let report = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(report.conflicts, 1, "{report:?}");
        assert!(h.store.get_memory("m1").expect("get").is_none(), "no resurrection");
        let log = read(&conflicts_path(&h.ws));
        assert!(log.contains("edited after delete"), "{log}");
        assert!(log.contains("deleted in SQLite"), "{log}");
    }

    #[test]
    fn a_tombstone_with_an_unchanged_entry_is_not_a_conflict() {
        let h = harness();
        let row = memory(&h.ws, "m1", "semantic", "Router", "body");
        h.store.upsert_memory(&row).expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        let stored = h.store.get_memory("m1").expect("get").expect("row");
        h.store.delete_memory("m1").expect("delete");
        h.store.record_tombstone(&stored).expect("tombstone");

        let report = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(report.conflicts, 0, "{report:?}");
        assert!(h.store.get_memory("m1").expect("get").is_none());
    }

    #[test]
    fn a_first_sync_adopts_identical_ids_and_flags_divergent_ones() {
        let h = harness();
        let row = memory(&h.ws, "m1", "semantic", "Router", "agreed text");
        h.store.upsert_memory(&row).expect("insert");
        // No export yet: both sides exist with no common base.
        let ledger = ledger_path(&h.ws);
        std::fs::create_dir_all(ledger.parent().expect("parent")).expect("dir");
        std::fs::write(
            &ledger,
            codec::render_ledger(&ws_str(&h), std::slice::from_ref(&row)),
        )
        .expect("write");

        let report = h.engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(report.conflicts, 0, "{report:?}");
        let stored = h.store.get_memory("m1").expect("get").expect("row");
        assert_eq!(
            stored.last_synced_hash.as_deref(),
            Some(stored.content_hash.as_str())
        );

        // Same id, different body, still no base: a flagged conflict, no guess.
        let d = harness();
        d.store
            .upsert_memory(&memory(&d.ws, "m1", "semantic", "Router", "agreed text"))
            .expect("insert");
        let ledger = ledger_path(&d.ws);
        std::fs::create_dir_all(ledger.parent().expect("parent")).expect("dir");
        std::fs::write(
            &ledger,
            codec::render_ledger(
                &ws_str(&d),
                &[memory(&d.ws, "m1", "semantic", "Router", "other text")],
            ),
        )
        .expect("write");
        let divergent = d
            .engine
            .sync(&d.ws, SyncDirection::Import, None)
            .expect("import");
        assert_eq!(divergent.conflicts, 1, "{divergent:?}");
        assert_eq!(
            d.store.get_memory("m1").expect("get").expect("row").body,
            "agreed text"
        );
    }

    #[test]
    fn a_noop_export_does_not_touch_the_file_or_the_baseline() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "T", "B"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        let before = std::fs::metadata(ledger_path(&h.ws)).expect("meta").modified().expect("mtime");
        let baseline = h.store.memory_sync_config(&ws_str(&h)).expect("config").last_synced_at;

        let again = h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        assert_eq!(again.exported, 0, "{again:?}");
        let after = std::fs::metadata(ledger_path(&h.ws)).expect("meta").modified().expect("mtime");
        assert_eq!(before, after, "a no-op export must not rewrite the ledger");
        assert_eq!(
            baseline,
            h.store.memory_sync_config(&ws_str(&h)).expect("config").last_synced_at
        );
    }

    #[test]
    fn a_concurrent_change_cancels_the_replace_and_is_reported() {
        let h = harness();
        let target = h.ws.join("plain.md");
        std::fs::write(&target, "A").expect("seed");
        let stale = sha256_hex(b"A");
        std::fs::write(&target, "B").expect("external edit");

        let outcome = replace_guarded(&target, "C", Some(&stale)).expect("guarded write");
        assert!(matches!(outcome, WriteOutcome::Concurrent));
        assert_eq!(read(&target), "B", "the concurrent edit wins");
        let leftovers: Vec<_> = std::fs::read_dir(&h.ws)
            .expect("dir")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "temp file left behind");
    }

    #[test]
    fn a_failed_digest_write_keeps_the_ledger_and_reports_partial_success() {
        let h = harness();
        std::fs::write(
            agents_path(&h.ws),
            format!("{}\nonly the start\n", agents_md::START_MARKER),
        )
        .expect("write agents");
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "procedural", "T", "B"))
            .expect("insert");

        let report = h
            .engine
            .sync(&h.ws, SyncDirection::Export, None)
            .expect("partial success is not an error");
        assert!(report.reason.as_deref().unwrap_or_default().contains("AGENTS.md"));
        assert_eq!(report.state, Some(SyncState::Dirty));
        assert!(ledger_path(&h.ws).exists(), "the ledger write must survive");
        assert!(read(&agents_path(&h.ws)).contains("only the start"));
    }

    #[test]
    fn a_person_edited_digest_is_reported_and_kept() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "procedural", "Run tests", "cargo test"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");

        let agents = agents_path(&h.ws);
        let edited = read(&agents).replace("Read this before you change code here.", "human note");
        std::fs::write(&agents, &edited).expect("human edit");
        patch_body(&h, "m1", "cargo test --workspace");

        let report = h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        assert!(
            report.reason.as_deref().unwrap_or_default().contains("changed by a person"),
            "{report:?}"
        );
        assert_eq!(read(&agents), edited, "the human bytes stay");
    }

    #[test]
    fn an_interruption_after_the_database_write_recovers_without_duplicates() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "Router", "first"))
            .expect("insert");
        h.engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        let ledger = ledger_path(&h.ws);
        std::fs::write(&ledger, read(&ledger).replace("first", "imported before the crash"))
            .expect("edit");

        h.engine.fail_next_at(FaultPoint::AfterDbMutation);
        assert!(h.engine.sync(&h.ws, SyncDirection::Import, None).is_err());
        let after_crash = h.store.get_memory("m1").expect("get").expect("row");
        assert_eq!(after_crash.body, "imported before the crash");
        assert_ne!(
            after_crash.last_synced_hash.as_deref(),
            Some(after_crash.content_hash.as_str()),
            "the baseline must not move before the file is written"
        );

        let engine = restart(&h);
        assert_ne!(engine.status(&h.ws).expect("status").state, SyncState::Synced);
        let report = engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(report.imported + report.updated, 0, "{report:?}");
        assert_eq!(total(&h), 1, "no duplicate rows after restart");
        assert_eq!(
            h.store.get_memory("m1").expect("get").expect("row").body,
            "imported before the crash"
        );
    }

    #[test]
    fn an_interruption_after_the_ledger_replace_recovers_from_the_file() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "procedural", "Gate", "cargo test"))
            .expect("insert");
        h.engine.fail_next_at(FaultPoint::AfterLedgerReplace);
        assert!(h.engine.sync(&h.ws, SyncDirection::Export, None).is_err());
        assert!(ledger_path(&h.ws).exists(), "the ledger is already durable");
        assert!(h.engine.status(&h.ws).expect("status").pending_exports >= 1);

        let engine = restart(&h);
        engine.sync(&h.ws, SyncDirection::Import, None).expect("import");
        assert_eq!(total(&h), 1);
        assert_eq!(
            engine.status(&h.ws).expect("status").state,
            SyncState::Synced
        );
        assert!(read(&ledger_path(&h.ws)).contains("cargo test"));
    }

    #[test]
    fn an_interruption_before_the_digest_completes_on_the_next_sync() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "procedural", "Gate", "cargo test"))
            .expect("insert");
        h.engine.fail_next_at(FaultPoint::BeforeDigest);
        let report = h
            .engine
            .sync(&h.ws, SyncDirection::Export, None)
            .expect("partial success");
        assert!(report.reason.is_some(), "{report:?}");
        assert!(ledger_path(&h.ws).exists());
        assert!(!agents_path(&h.ws).exists(), "digest was not written yet");
        assert_ne!(h.engine.status(&h.ws).expect("status").state, SyncState::Synced);

        let engine = restart(&h);
        let done = engine.sync(&h.ws, SyncDirection::Export, None).expect("export");
        assert!(done.reason.is_none(), "{done:?}");
        assert!(agents_path(&h.ws).exists());
        assert_eq!(total(&h), 1);
        assert_eq!(
            engine.status(&h.ws).expect("status").state,
            SyncState::Synced
        );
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
        std::fs::write(&ledger, "external").expect("edit");
        let edited = SyncEngine::file_hash(&ledger).expect("hash");
        assert!(!h.engine.is_self_write(&ledger, &edited));
    }

    #[test]
    fn lockdown_blocks_export_and_keeps_a_background_run_quiet() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "T", "B"))
            .expect("insert");
        h.lockdown.set(true);
        let err = h
            .engine
            .sync(&h.ws, SyncDirection::Export, None)
            .expect_err("must refuse");
        assert!(matches!(err, SyncError::Locked));
        assert_eq!(err.status(), 423);
        let report = h.engine.export_if_idle(&h.ws).expect("background run");
        assert!(report.skipped);
        assert!(!ledger_path(&h.ws).exists());
        h.lockdown.set(false);
    }

    #[test]
    fn note_memory_change_marks_the_workspace_dirty_without_writing_files() {
        let h = harness();
        h.store
            .upsert_memory(&memory(&h.ws, "m1", "semantic", "T", "B"))
            .expect("insert");
        h.engine.note_memory_change(&h.ws);
        assert_eq!(
            h.store.memory_sync_config(&ws_str(&h)).expect("config").state,
            "dirty"
        );
        assert!(!ledger_path(&h.ws).exists());
    }

    #[test]
    fn status_reports_uninitialized_on_a_fresh_workspace() {
        let h = harness();
        let status = h.engine.status(&h.ws).expect("status");
        assert_eq!(status.state, SyncState::Uninitialized);
        assert_eq!(status.pending_exports, 0);
    }

    #[test]
    fn config_patch_toggles_persist() {
        let h = harness();
        let status = h
            .engine
            .set_config(
                &h.ws,
                &SyncConfigPatch {
                    workspace: ws_str(&h),
                    auto_sync_enabled: Some(false),
                    agents_md_enabled: Some(false),
                },
            )
            .expect("patch");
        assert!(!status.auto_sync_enabled);
        assert!(!status.agents_md_enabled);
    }

    #[test]
    fn a_non_directory_workspace_is_rejected() {
        let h = harness();
        let err = h
            .engine
            .status(&h.ws.join("missing-dir"))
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
        assert!(temp_left.is_empty());
    }
}
