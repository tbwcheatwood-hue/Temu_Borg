//! Process-wide handle for repo-memory sync.
//!
//! One [`SyncEngine`] serves every workspace, and one file watcher runs per
//! workspace that the operator opens. The hub keeps both in one place so the
//! gateway, the MCP tool and the background tick all use the same instances.

use crate::mcp::lockdown::McpLockdown;
use crate::repo_memory::sync::SyncEngine;
use crate::repo_memory::{
    SyncConfigPatch, SyncDirection, SyncError, SyncReport, SyncStatus,
};
use crate::store::Store;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub struct RepoMemoryHub {
    engine: Arc<SyncEngine>,
    watchers: Mutex<HashMap<PathBuf, tokio::task::JoinHandle<()>>>,
}

impl RepoMemoryHub {
    pub fn new(store: Arc<Store>, lockdown: Arc<McpLockdown>) -> Arc<Self> {
        Arc::new(Self {
            engine: Arc::new(SyncEngine::new(store, lockdown)),
            watchers: Mutex::new(HashMap::new()),
        })
    }

    pub fn engine(&self) -> &Arc<SyncEngine> {
        &self.engine
    }

    /// Start the watcher for a workspace once. A watcher that already exited is
    /// replaced so a long session keeps picking up external edits.
    pub fn ensure_watcher(&self, workspace: &Path) {
        let key = workspace.to_path_buf();
        {
            let mut watchers = self.watchers.lock().expect("watcher lock poisoned");
            if let Some(handle) = watchers.get(&key)
                && !handle.is_finished()
            {
                return;
            }
            if let Some(handle) =
                crate::repo_memory::watcher::spawn_memory_watcher(Arc::clone(&self.engine), key.clone())
            {
                watchers.insert(key, handle);
            }
        }
    }

    pub fn status(&self, workspace: &Path) -> Result<SyncStatus, SyncError> {
        self.ensure_watcher(workspace);
        self.engine.status(workspace)
    }

    pub fn sync(
        &self,
        workspace: &Path,
        direction: SyncDirection,
        include_agents_md: Option<bool>,
    ) -> Result<SyncReport, SyncError> {
        self.ensure_watcher(workspace);
        self.engine.sync(workspace, direction, include_agents_md)
    }

    pub fn set_config(
        &self,
        workspace: &Path,
        patch: &SyncConfigPatch,
    ) -> Result<SyncStatus, SyncError> {
        self.engine.set_config(workspace, patch)
    }

    /// Mark the workspace dirty after a memory write. The debounced export runs
    /// from the watcher tick, so an API write never blocks on file I/O.
    pub fn note_change(&self, workspace: &Path) {
        self.engine.note_memory_change(workspace);
        self.ensure_watcher(workspace);
    }
}
