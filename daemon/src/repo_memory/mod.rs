//! Bidirectional repo memory.
//!
//! The daemon keeps workspace memories in SQLite (WAL + FTS5) and mirrors them
//! into two files that other agents already read:
//!
//! * `<workspace>/.temu-borg/memory.md` — the full ledger, one entry per memory.
//! * `<workspace>/AGENTS.md` — a bounded digest between sentinel markers.
//!
//! Both directions are hash based: the daemon records the hash it last wrote so
//! an import can tell a daemon write from a human or external-agent edit, and a
//! true conflict is preserved instead of overwritten.

use std::path::{Path, PathBuf};

pub mod agents_md;
pub mod codec;
pub mod hub;
pub mod jail;
pub mod sync;
pub mod watcher;

/// Directory that holds the ledger and the conflict log.
pub const LEDGER_DIR: &str = ".temu-borg";
/// Full workspace ledger, readable and editable by any agent.
pub const LEDGER_FILE: &str = "memory.md";
/// Conflict log appended by the importer, never overwritten in place.
pub const CONFLICTS_FILE: &str = "memory.conflicts.md";
/// Project instruction file that receives the managed digest block.
pub const AGENTS_FILE: &str = "AGENTS.md";
/// MCP tool name that triggers an explicit sync.
pub const SYNC_TOOL_NAME: &str = "memory_sync";

/// Closed set of memory sections. The order is the ledger order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryKind {
    Pinned,
    Procedural,
    Semantic,
    Episodic,
}

impl MemoryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pinned => "pinned",
            Self::Procedural => "procedural",
            Self::Semantic => "semantic",
            Self::Episodic => "episodic",
        }
    }

    pub fn heading(self) -> &'static str {
        match self {
            Self::Pinned => "## Pinned",
            Self::Procedural => "## Procedural",
            Self::Semantic => "## Semantic",
            Self::Episodic => "## Episodic",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "pinned" => Some(Self::Pinned),
            "procedural" => Some(Self::Procedural),
            "semantic" => Some(Self::Semantic),
            "episodic" => Some(Self::Episodic),
            _ => None,
        }
    }

    /// Parse a `## Section` heading from the ledger.
    pub fn parse_heading(line: &str) -> Option<Self> {
        let title = line.trim().strip_prefix("## ")?.trim();
        Self::parse(title)
    }

    pub const ALL: [Self; 4] = [
        Self::Pinned,
        Self::Procedural,
        Self::Semantic,
        Self::Episodic,
    ];
}

/// What the console and the API report about one workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncState {
    Synced,
    Dirty,
    Conflict,
    Locked,
    Uninitialized,
}

impl SyncState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::Dirty => "dirty",
            Self::Conflict => "conflict",
            Self::Locked => "locked",
            Self::Uninitialized => "uninitialized",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "synced" => Self::Synced,
            "dirty" => Self::Dirty,
            "conflict" => Self::Conflict,
            "locked" => Self::Locked,
            _ => Self::Uninitialized,
        }
    }
}

/// Which way a manual sync moves data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncDirection {
    Export,
    Import,
    Both,
}

impl SyncDirection {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "export" => Some(Self::Export),
            "import" => Some(Self::Import),
            "both" => Some(Self::Both),
            _ => None,
        }
    }

    /// Direction that writes files, so the read-only lockdown applies.
    pub fn writes_files(self) -> bool {
        matches!(self, Self::Export | Self::Both)
    }
}

/// `GET /api/memories/sync/status` body.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SyncStatus {
    pub state: SyncState,
    pub last_synced_at: Option<i64>,
    pub pending_exports: usize,
    pub conflict_count: usize,
    pub agents_md_enabled: bool,
    pub auto_sync_enabled: bool,
    pub ledger_path: String,
    pub agents_md_path: String,
}

/// `POST /api/memories/sync` body.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct SyncRequest {
    pub workspace: String,
    pub direction: SyncDirection,
    #[serde(default)]
    pub include_agents_md: Option<bool>,
}

/// `PATCH /api/memories/sync/config` body.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct SyncConfigPatch {
    pub workspace: String,
    #[serde(default)]
    pub auto_sync_enabled: Option<bool>,
    #[serde(default)]
    pub agents_md_enabled: Option<bool>,
}

/// Structured counts returned by a sync run and by the MCP tool.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SyncReport {
    pub exported: usize,
    pub imported: usize,
    pub updated: usize,
    pub deleted: usize,
    pub conflicts: usize,
    pub state: Option<SyncState>,
    pub ledger_path: Option<String>,
    pub agents_md_path: Option<String>,
    pub skipped: bool,
    pub reason: Option<String>,
}

impl SyncReport {
    pub fn status(state: SyncState) -> Self {
        Self {
            state: Some(state),
            ..Self::default()
        }
    }
}

/// Failures a caller can act on. Each maps to one HTTP status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncError {
    /// Global MCP read-only lockdown is engaged.
    Locked,
    /// The path escapes the workspace root, or is a symlink that does.
    OutsideWorkspace { path: String, reason: String },
    /// `AGENTS.md` has one sentinel but not the other.
    MalformedAgentsMarkers { detail: String },
    /// The workspace root does not exist or is not a directory.
    UnknownWorkspace { path: String },
    /// SQLite or file I/O failed.
    Io { detail: String },
    /// A request field is invalid.
    Invalid { detail: String },
}

impl SyncError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Locked => "memory_sync_locked",
            Self::OutsideWorkspace { .. } => "memory_sync_outside_workspace",
            Self::MalformedAgentsMarkers { .. } => "memory_sync_malformed_markers",
            Self::UnknownWorkspace { .. } => "memory_sync_unknown_workspace",
            Self::Io { .. } => "memory_sync_io",
            Self::Invalid { .. } => "memory_sync_invalid",
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            Self::Locked => 423,
            Self::OutsideWorkspace { .. } => 403,
            Self::MalformedAgentsMarkers { .. } => 409,
            Self::UnknownWorkspace { .. } => 404,
            Self::Io { .. } => 500,
            Self::Invalid { .. } => 400,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Locked => "read-only MCP lockdown is engaged; repo memory cannot be written".into(),
            Self::OutsideWorkspace { path, reason } => {
                format!("{path} is outside the workspace root: {reason}")
            }
            Self::MalformedAgentsMarkers { detail } => {
                format!("AGENTS.md sentinel markers are malformed: {detail}")
            }
            Self::UnknownWorkspace { path } => format!("workspace root {path} is not a directory"),
            Self::Io { detail } => detail.clone(),
            Self::Invalid { detail } => detail.clone(),
        }
    }
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.message())
    }
}

impl From<std::io::Error> for SyncError {
    fn from(err: std::io::Error) -> Self {
        Self::Io {
            detail: err.to_string(),
        }
    }
}

impl From<anyhow::Error> for SyncError {
    fn from(err: anyhow::Error) -> Self {
        Self::Io {
            detail: format!("{err:#}"),
        }
    }
}

/// `<workspace>/.temu-borg/memory.md`
pub fn ledger_path(workspace: &Path) -> PathBuf {
    workspace.join(LEDGER_DIR).join(LEDGER_FILE)
}

/// `<workspace>/.temu-borg/memory.conflicts.md`
pub fn conflicts_path(workspace: &Path) -> PathBuf {
    workspace.join(LEDGER_DIR).join(CONFLICTS_FILE)
}

/// `<workspace>/AGENTS.md`
pub fn agents_path(workspace: &Path) -> PathBuf {
    workspace.join(AGENTS_FILE)
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Stable id for a memory that came from a file without one.
pub fn memory_id_for(workspace: &str, title: &str) -> String {
    let hash = crate::store::MemoryRecord::content_hash_hash(&[workspace, title.trim()]);
    format!("mem_{}", &hash[..24])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_round_trip_through_headings() {
        for kind in MemoryKind::ALL {
            assert_eq!(MemoryKind::parse_heading(kind.heading()), Some(kind));
            assert_eq!(MemoryKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(MemoryKind::parse_heading("### Pinned"), None);
        assert_eq!(MemoryKind::parse_heading("## Notes"), None);
    }

    #[test]
    fn states_and_directions_round_trip() {
        for state in [
            SyncState::Synced,
            SyncState::Dirty,
            SyncState::Conflict,
            SyncState::Locked,
            SyncState::Uninitialized,
        ] {
            assert_eq!(SyncState::parse(state.as_str()), state);
        }
        for dir in [SyncDirection::Export, SyncDirection::Import, SyncDirection::Both] {
            assert_eq!(SyncDirection::parse(dir_str(dir)), Some(dir));
        }
        assert!(SyncDirection::Export.writes_files());
        assert!(SyncDirection::Both.writes_files());
        assert!(!SyncDirection::Import.writes_files());
    }

    fn dir_str(dir: SyncDirection) -> &'static str {
        match dir {
            SyncDirection::Export => "export",
            SyncDirection::Import => "import",
            SyncDirection::Both => "both",
        }
    }

    #[test]
    fn errors_map_to_expected_status_codes() {
        assert_eq!(SyncError::Locked.status(), 423);
        assert_eq!(
            SyncError::OutsideWorkspace {
                path: "/etc/passwd".into(),
                reason: "outside".into()
            }
            .status(),
            403
        );
        assert_eq!(
            SyncError::MalformedAgentsMarkers {
                detail: "unmatched end".into()
            }
            .status(),
            409
        );
        assert_eq!(SyncError::Invalid { detail: "x".into() }.status(), 400);
    }

    #[test]
    fn generated_ids_are_stable_and_distinct() {
        let a = memory_id_for("/w", "Build");
        assert_eq!(a, memory_id_for("/w", "Build"));
        assert_ne!(a, memory_id_for("/w", "Test"));
        assert!(a.starts_with("mem_"));
        assert_eq!(a.len(), 28);
    }
}
