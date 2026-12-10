//! SQLite-backed persistent storage.
//!
//! Persists node identities, configurations, role assignments, model metadata,
//! scheduling settings, trusted-node lists, and historical performance metrics.

use crate::config::SchedulingProfile;
use crate::identity::{NodeId, TrustState};
use crate::trace::{SpanRecord, TraceSummary};
use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// A trusted or paired peer restored from disk, including the address it was pinned to.
#[derive(Debug, Clone)]
pub struct PinnedPeer {
    pub node_id: NodeId,
    pub name: String,
    pub trust: TrustState,
    pub address: std::net::IpAddr,
    pub api_port: u16,
    pub inference_port: u16,
}

/// A persisted peer endpoint restored from SQLite.
#[derive(Debug, Clone)]
pub struct StoredEndpoint {
    pub node_id: NodeId,
    pub address: std::net::IpAddr,
    pub api_port: u16,
    pub inference_port: u16,
    pub rpc_port: u16,
    pub interface_name: Option<String>,
    pub network_type: crate::discovery::interfaces::NetworkType,
    pub verified: bool,
    pub last_seen: i64,
    pub host_label: Option<String>,
}

/// A non-revoked peer reloaded after a restart, with every stored address.
#[derive(Debug, Clone)]
pub struct PersistedPeer {
    pub node_id: NodeId,
    pub name: String,
    pub trust: TrustState,
    pub address: Option<std::net::IpAddr>,
    pub api_port: Option<u16>,
    pub inference_port: u16,
    pub last_seen: i64,
}

/// One workspace memory: the durable row the ledger file mirrors.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryRecord {
    pub id: String,
    pub workspace: String,
    /// `pinned`, `procedural`, `semantic` or `episodic`.
    pub kind: String,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub pinned: bool,
    /// SHA-256 of the canonical content, recomputed on every write.
    pub content_hash: String,
    /// Hash of the last content the daemon wrote to disk for this row.
    pub last_synced_hash: Option<String>,
    pub last_synced_at: Option<i64>,
    /// `api`, `file`, `distill` or `mcp`.
    pub sync_source: String,
    pub created_at: i64,
    pub updated_at: i64,
}

impl MemoryRecord {
    pub fn content_hash_hash(parts: &[&str]) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        for part in parts {
            hasher.update(part.as_bytes());
            hasher.update([0u8]);
        }
        hex::encode(hasher.finalize())
    }

    /// Canonical hash of the fields that live in the markdown body.
    pub fn compute_content_hash(kind: &str, title: &str, body: &str, tags: &[String]) -> String {
        Self::content_hash_hash(&[kind, title.trim(), body.trim(), &tags.join(",")])
    }
}

/// Per-workspace repo-memory sync settings and last observed state.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MemorySyncConfig {
    pub workspace: String,
    pub auto_sync_enabled: bool,
    pub agents_md_enabled: bool,
    pub last_synced_at: Option<i64>,
    pub state: String,
    pub conflict_count: i64,
    /// Hash of the `AGENTS.md` block the daemon last generated.
    pub last_digest_hash: Option<String>,
}

impl MemorySyncConfig {
    pub fn new(workspace: impl Into<String>) -> Self {
        Self {
            workspace: workspace.into(),
            auto_sync_enabled: true,
            agents_md_enabled: true,
            last_synced_at: None,
            state: "uninitialized".into(),
            conflict_count: 0,
            last_digest_hash: None,
        }
    }
}

/// A memory the operator deleted from SQLite. Kept so an import can tell a
/// removal here from an id it never knew.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryTombstone {
    pub workspace: String,
    pub id: String,
    pub title: String,
    pub content_hash: String,
    pub deleted_at: i64,
}

const MEMORY_COLUMNS: &str = "id, workspace, kind, title, body, tags, pinned, content_hash, \
     last_synced_hash, last_synced_at, sync_source, created_at, updated_at";

fn row_to_memory(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRecord> {
    let tags: String = row.get(5)?;
    Ok(MemoryRecord {
        id: row.get(0)?,
        workspace: row.get(1)?,
        kind: row.get(2)?,
        title: row.get(3)?,
        body: row.get(4)?,
        tags: tags
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect(),
        pinned: row.get::<_, i64>(6)? != 0,
        content_hash: row.get(7)?,
        last_synced_hash: row.get(8)?,
        last_synced_at: row.get(9)?,
        sync_source: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

/// Turn free text into a safe FTS5 query: quoted terms joined by `AND`.
/// FTS5 interprets `"`, `*`, `(`, `:`, `-` and friends as syntax, so they are
/// stripped instead of escaping a hostile query into a SQL error.
pub fn sanitize_fts_query(raw: &str) -> String {
    let terms: Vec<String> = raw
        .split_whitespace()
        .map(|term| {
            term.chars()
                .filter(|c| c.is_alphanumeric() || *c == '_')
                .collect::<String>()
        })
        .filter(|term| !term.is_empty())
        .map(|term| format!("\"{term}\""))
        .collect();
    terms.join(" AND ")
}

/// Per-node operator settings persisted across restarts.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct NodeSettings {
    #[serde(default)]
    pub pinned_models: Vec<String>,
    #[serde(default)]
    pub lock_loaded_model: bool,
    #[serde(default)]
    pub mcp_allowlist: Vec<String>,
    #[serde(default)]
    pub mcp_denylist: Vec<String>,
    #[serde(default)]
    pub draining: bool,
    #[serde(default)]
    pub max_concurrency: Option<usize>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct StoredMessage {
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub images: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    #[serde(default)]
    pub created_at: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StoredConversation {
    pub id: String,
    pub title: String,
    pub title_edited: bool,
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_summary: Option<String>,
    #[serde(default)]
    pub compacted_count: usize,
    #[serde(default = "default_conv_version")]
    pub version: i64,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub messages: Vec<StoredMessage>,
}

fn default_conv_version() -> i64 {
    1
}

#[derive(Debug)]
pub enum UpsertOutcome {
    Saved(StoredConversation),
    VersionConflict { current: StoredConversation },
}

#[derive(Debug)]
pub enum CompactOutcome {
    Compacted(StoredConversation),
    NotFound,
    NothingToCompact,
    VersionConflict { current: StoredConversation },
}

#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "baseline_schema",
        sql: "",
    },
    Migration {
        version: 2,
        name: "conversations_persistence",
        sql: "
            CREATE TABLE IF NOT EXISTS conversations (
                id                 TEXT PRIMARY KEY,
                title              TEXT NOT NULL,
                title_edited       INTEGER NOT NULL DEFAULT 0,
                pinned             INTEGER NOT NULL DEFAULT 0,
                meta_json          TEXT,
                compaction_summary TEXT,
                compacted_count    INTEGER NOT NULL DEFAULT 0,
                version            INTEGER NOT NULL DEFAULT 1,
                created_at         INTEGER NOT NULL,
                updated_at         INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_conversations_pinned_updated
                ON conversations(pinned DESC, updated_at DESC);
            CREATE TABLE IF NOT EXISTS conversation_messages (
                id              INTEGER PRIMARY KEY AUTOINCREMENT,
                conversation_id TEXT NOT NULL,
                seq             INTEGER NOT NULL,
                role            TEXT NOT NULL,
                content         TEXT NOT NULL,
                images_json     TEXT,
                metadata_json   TEXT,
                created_at      INTEGER NOT NULL,
                FOREIGN KEY (conversation_id) REFERENCES conversations(id) ON DELETE CASCADE
            );
            CREATE UNIQUE INDEX IF NOT EXISTS idx_conv_messages_order
                ON conversation_messages(conversation_id, seq);
        ",
    },
    Migration {
        version: 3,
        name: "w3c_trace_spans",
        sql: "
            CREATE TABLE IF NOT EXISTS trace_spans (
                trace_id        TEXT NOT NULL,
                span_id         TEXT NOT NULL,
                parent_span_id  TEXT,
                name            TEXT NOT NULL,
                node_id         TEXT,
                caller_identity TEXT,
                status          TEXT NOT NULL,
                start_ms        INTEGER NOT NULL,
                duration_ms     INTEGER NOT NULL DEFAULT 0,
                attributes_json TEXT,
                created_at      INTEGER NOT NULL,
                PRIMARY KEY (trace_id, span_id)
            );
            CREATE INDEX IF NOT EXISTS idx_trace_spans_trace_start
                ON trace_spans(trace_id, start_ms ASC);
            CREATE INDEX IF NOT EXISTS idx_trace_spans_start
                ON trace_spans(start_ms DESC);
        ",
    },
    Migration {
        version: 4,
        name: "workspace_memories_and_repo_sync",
        sql: "
            CREATE TABLE IF NOT EXISTS memories (
                id               TEXT PRIMARY KEY,
                workspace        TEXT NOT NULL,
                kind             TEXT NOT NULL,
                title            TEXT NOT NULL,
                body             TEXT NOT NULL,
                tags             TEXT NOT NULL DEFAULT '',
                pinned           INTEGER NOT NULL DEFAULT 0,
                content_hash     TEXT NOT NULL,
                last_synced_hash TEXT,
                last_synced_at   INTEGER,
                sync_source      TEXT NOT NULL DEFAULT 'api',
                created_at       INTEGER NOT NULL,
                updated_at       INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_memories_workspace_rank
                ON memories(workspace, pinned DESC, kind, title, id);
            CREATE INDEX IF NOT EXISTS idx_memories_updated
                ON memories(updated_at DESC);
            CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
                title, body, tags,
                content='memories',
                content_rowid='rowid',
                tokenize='unicode61'
            );
            CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN
                INSERT INTO memories_fts(rowid, title, body, tags)
                VALUES (new.rowid, new.title, new.body, new.tags);
            END;
            CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN
                INSERT INTO memories_fts(memories_fts, rowid, title, body, tags)
                VALUES ('delete', old.rowid, old.title, old.body, old.tags);
            END;
            CREATE TRIGGER IF NOT EXISTS memories_au AFTER UPDATE ON memories BEGIN
                INSERT INTO memories_fts(memories_fts, rowid, title, body, tags)
                VALUES ('delete', old.rowid, old.title, old.body, old.tags);
                INSERT INTO memories_fts(rowid, title, body, tags)
                VALUES (new.rowid, new.title, new.body, new.tags);
            END;
            CREATE TABLE IF NOT EXISTS memory_sync_config (
                workspace         TEXT PRIMARY KEY,
                auto_sync_enabled INTEGER NOT NULL DEFAULT 1,
                agents_md_enabled INTEGER NOT NULL DEFAULT 1,
                last_synced_at    INTEGER,
                state             TEXT NOT NULL DEFAULT 'uninitialized',
                conflict_count    INTEGER NOT NULL DEFAULT 0,
                updated_at        INTEGER NOT NULL
            );
        ",
    },
    Migration {
        version: 5,
        name: "repo_sync_tombstones_and_digest_baseline",
        sql: "
            -- A delete is recorded so an import can tell a removal here from an
            -- id it never knew, and keep a delete-versus-edit conflict.
            CREATE TABLE IF NOT EXISTS memory_tombstones (
                workspace    TEXT NOT NULL,
                id           TEXT NOT NULL,
                title        TEXT NOT NULL,
                content_hash TEXT NOT NULL,
                deleted_at   INTEGER NOT NULL,
                PRIMARY KEY (workspace, id)
            );
            -- Hash of the AGENTS.md block the daemon last generated, so a human
            -- edit inside the block can be reported as drift instead of being
            -- silently regenerated over.
            ALTER TABLE memory_sync_config ADD COLUMN last_digest_hash TEXT;
        ",
    },
];

pub fn apply_migrations(conn: &mut Connection, migrations: &[Migration]) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             version    INTEGER PRIMARY KEY,
             name       TEXT NOT NULL,
             applied_at INTEGER NOT NULL
         );",
    )?;
    let applied: std::collections::HashSet<i64> = {
        let mut stmt = conn.prepare("SELECT version FROM schema_migrations")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        rows.collect::<std::result::Result<std::collections::HashSet<_>, _>>()?
    };
    for migration in migrations {
        if applied.contains(&migration.version) {
            continue;
        }
        let tx = conn.transaction()?;
        if !migration.sql.trim().is_empty() {
            tx.execute_batch(migration.sql)?;
        }
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
            params![migration.version, migration.name, Utc::now().timestamp_millis()],
        )?;
        tx.commit()?;
    }
    Ok(())
}

fn ensure_node_columns(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(nodes)")?;
    let names: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (column, kind) in [("address", "TEXT"), ("api_port", "INTEGER"), ("inference_port", "INTEGER")] {
        if !names.iter().any(|name| name == column) {
            conn.execute(&format!("ALTER TABLE nodes ADD COLUMN {column} {kind}"), [])?;
        }
    }
    Ok(())
}

fn ensure_endpoint_columns(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(peer_endpoints)")?;
    let names: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !names.iter().any(|name| name == "host_label") {
        conn.execute("ALTER TABLE peer_endpoints ADD COLUMN host_label TEXT", [])?;
    }
    Ok(())
}

/// Wrapper around a synchronous SQLite connection for use from async tasks.
pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).context("creating store directory")?;
        }
        let mut conn = Connection::open(path).context("opening sqlite database")?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;",
        )
        .context("configuring sqlite pragmas")?;
        conn.execute_batch(include_str!("schema.sql"))
            .context("applying schema")?;
        ensure_node_columns(&conn).context("extending node table")?;
        ensure_endpoint_columns(&conn).context("extending peer endpoint table")?;
        apply_migrations(&mut conn, MIGRATIONS).context("applying schema migrations")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Run a blocking store operation on Tokio's blocking thread pool so
    /// SQLite I/O never stalls async HTTP/SSE worker threads.
    pub async fn run_blocking<F, T>(self: &Arc<Self>, f: F) -> Result<T>
    where
        F: FnOnce(&Store) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || f(&store))
            .await
            .context("sqlite blocking task panicked")?
    }

    pub fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("store lock poisoned")
    }

    // ---- Node registry ----

    pub fn upsert_node(
        &self,
        id: &NodeId,
        name: &str,
        os: &str,
        arch: &str,
        trust: TrustState,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO nodes (node_id, name, os, arch, trust, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(node_id) DO UPDATE SET
               name=excluded.name, os=excluded.os, arch=excluded.arch,
               trust=excluded.trust, last_seen=excluded.last_seen",
            params![
                id.to_hex(),
                name,
                os,
                arch,
                trust as i32,
                Utc::now().timestamp()
            ],
        )?;
        Ok(())
    }

    /// Insert a peer or refresh its name, trust, and last_seen without wiping os/arch.
    pub fn remember_peer(&self, id: &NodeId, name: &str, trust: TrustState) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO nodes (node_id, name, os, arch, trust, last_seen)
             VALUES (?1, ?2, 'unknown', 'unknown', ?3, ?4)
             ON CONFLICT(node_id) DO UPDATE SET
               name=excluded.name, trust=excluded.trust, last_seen=excluded.last_seen",
            params![id.to_hex(), name, trust as i32, Utc::now().timestamp()],
        )?;
        Ok(())
    }

    pub fn set_node_trust(&self, id: &NodeId, trust: TrustState) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE nodes SET trust=?2 WHERE node_id=?1",
            params![id.to_hex(), trust as i32],
        )?;
        Ok(())
    }

    /// Persisted trust for a node, or `None` if it has never been seen.
    pub fn node_trust(&self, id: &NodeId) -> Result<Option<TrustState>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT trust FROM nodes WHERE node_id=?1")?;
        let row = stmt.query_row(params![id.to_hex()], |r| r.get::<_, i32>(0));
        match row {
            Ok(raw) => Ok(TrustState::from_i32(raw)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Remember the address a trusted or paired peer was approved at.
    pub fn set_pinned_endpoint(
        &self,
        id: &NodeId,
        address: std::net::IpAddr,
        api_port: u16,
        inference_port: u16,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE nodes SET address=?2, api_port=?3, inference_port=?4 WHERE node_id=?1",
            params![id.to_hex(), address.to_string(), api_port, inference_port],
        )?;
        Ok(())
    }

    pub fn clear_pinned_endpoint(&self, id: &NodeId) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE nodes SET address=NULL, api_port=NULL, inference_port=NULL WHERE node_id=?1",
            params![id.to_hex()],
        )?;
        Ok(())
    }

    /// Persist or update one of a peer's multi-path endpoints.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_peer_endpoint(
        &self,
        node_id: &NodeId,
        address: std::net::IpAddr,
        api_port: u16,
        inference_port: u16,
        rpc_port: u16,
        interface_name: Option<&str>,
        network_type: crate::discovery::interfaces::NetworkType,
        verified: bool,
        host_label: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO peer_endpoints (
                 node_id, address, api_port, inference_port, rpc_port,
                 interface_name, network_type, verified, last_seen, host_label
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(node_id, address, api_port) DO UPDATE SET
                 inference_port = excluded.inference_port,
                 rpc_port = excluded.rpc_port,
                 interface_name = COALESCE(excluded.interface_name, peer_endpoints.interface_name),
                 network_type = excluded.network_type,
                 verified = MAX(peer_endpoints.verified, excluded.verified),
                 last_seen = excluded.last_seen,
                 host_label = COALESCE(excluded.host_label, peer_endpoints.host_label)",
            params![
                node_id.to_hex(),
                address.to_string(),
                api_port as i64,
                inference_port as i64,
                rpc_port as i64,
                interface_name,
                network_type.to_string(),
                if verified { 1i64 } else { 0i64 },
                Utc::now().timestamp(),
                host_label,
            ],
        )?;
        Ok(())
    }

    pub fn remove_peer_endpoint(
        &self,
        node_id: &NodeId,
        address: std::net::IpAddr,
        api_port: u16,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "DELETE FROM peer_endpoints WHERE node_id=?1 AND address=?2 AND api_port=?3",
            params![node_id.to_hex(), address.to_string(), api_port as i64],
        )?;
        Ok(())
    }

    pub fn clear_peer_endpoints(&self, node_id: &NodeId) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "DELETE FROM peer_endpoints WHERE node_id=?1",
            params![node_id.to_hex()],
        )?;
        Ok(())
    }

    pub fn peer_endpoints(&self, node_id: &NodeId) -> Result<Vec<StoredEndpoint>> {
        use crate::discovery::interfaces::NetworkType;
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT address, api_port, inference_port, rpc_port, interface_name, network_type, verified, last_seen, host_label
             FROM peer_endpoints WHERE node_id=?1 ORDER BY verified DESC, last_seen DESC",
        )?;
        let rows = stmt.query_map(params![node_id.to_hex()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, Option<String>>(8)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (addr_str, api_port, inf_port, rpc_port, iface, net_str, verified, last_seen, host_label) = row?;
            let Ok(address) = addr_str.parse() else { continue };
            let Ok(api_port) = u16::try_from(api_port) else { continue };
            if api_port == 0 {
                continue;
            }
            let inference_port = u16::try_from(inf_port).unwrap_or(1234);
            let rpc_port = u16::try_from(rpc_port).unwrap_or(0);
            let network_type = match net_str.as_str() {
                "ethernet" => NetworkType::Ethernet,
                "wifi" => NetworkType::Wifi,
                "loopback" => NetworkType::Loopback,
                "virtual" => NetworkType::Virtual,
                "routed_lan" => NetworkType::RoutedLan,
                _ => NetworkType::Unknown,
            };
            out.push(StoredEndpoint {
                node_id: *node_id,
                address,
                api_port,
                inference_port,
                rpc_port,
                interface_name: iface,
                network_type,
                verified: verified != 0,
                last_seen,
                host_label,
            });
        }
        Ok(out)
    }

    pub fn set_endpoint_host_label(
        &self,
        node_id: &NodeId,
        address: std::net::IpAddr,
        api_port: u16,
        host_label: &str,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE peer_endpoints SET host_label=?4 WHERE node_id=?1 AND address=?2 AND api_port=?3",
            params![node_id.to_hex(), address.to_string(), api_port as i64, host_label],
        )?;
        Ok(())
    }

    /// Every non-revoked peer, including discovered peers that were never pinned.
    pub fn persisted_peers(&self) -> Result<Vec<PersistedPeer>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT node_id, name, trust, address, api_port, inference_port, last_seen
             FROM nodes
             WHERE trust != 3",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i32>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (hex, name, raw, address, api_port, inference_port, last_seen) = row?;
            let (Ok(id), Some(trust)) = (NodeId::try_from(hex.as_str()), TrustState::from_i32(raw)) else {
                continue;
            };
            let address = address.and_then(|text| text.parse().ok());
            let api_port = api_port.and_then(|port| u16::try_from(port).ok()).filter(|port| *port != 0);
            let inference_port = inference_port.and_then(|port| u16::try_from(port).ok()).unwrap_or(0);
            out.push(PersistedPeer {
                node_id: id,
                name,
                trust,
                address,
                api_port,
                inference_port,
                last_seen,
            });
        }
        Ok(out)
    }

    /// Trusted and paired peers that have a stored address. Loaded before discovery
    /// so the first beacon after a restart cannot choose a new address.
    pub fn pinned_peers(&self) -> Result<Vec<PinnedPeer>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT node_id, name, trust, address, api_port, inference_port
             FROM nodes
             WHERE trust IN (1, 2) AND address IS NOT NULL AND api_port IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i32>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<i64>>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (hex, name, raw, address, api_port, inference_port) = row?;
            let (Ok(id), Some(trust)) = (NodeId::try_from(hex.as_str()), TrustState::from_i32(raw)) else {
                continue;
            };
            let Ok(address) = address.parse() else { continue };
            let Ok(api_port) = u16::try_from(api_port) else { continue };
            if api_port == 0 {
                continue;
            }
            let inference_port = inference_port.and_then(|p| u16::try_from(p).ok()).unwrap_or(0);
            out.push(PinnedPeer {
                node_id: id,
                name,
                trust,
                address,
                api_port,
                inference_port,
            });
        }
        Ok(out)
    }

    /// Nodes whose trust was explicitly set (trusted, paired or revoked).
    pub fn nodes_with_trust(&self) -> Result<Vec<(NodeId, TrustState)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT node_id, trust FROM nodes WHERE trust != 0")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i32>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (hex, raw) = row?;
            if let (Ok(id), Some(trust)) = (NodeId::try_from(hex.as_str()), TrustState::from_i32(raw)) {
                out.push((id, trust));
            }
        }
        Ok(out)
    }

    /// Keep only the newest `keep` routing-log rows so the table cannot grow forever.
    pub fn prune_routing_log(&self, keep: usize) -> Result<()> {
        let conn = self.conn();
        if keep == 0 {
            conn.execute("DELETE FROM routing_log", [])?;
            return Ok(());
        }
        conn.execute(
            "DELETE FROM routing_log WHERE id <= (
                 SELECT id FROM routing_log ORDER BY id DESC LIMIT 1 OFFSET ?1
             )",
            params![keep as i64],
        )?;
        Ok(())
    }

    pub fn set_node_offline(&self, id: &NodeId) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE nodes SET online=0 WHERE node_id=?1",
            params![id.to_hex()],
        )?;
        Ok(())
    }

    pub fn touch_node(&self, id: &NodeId) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE nodes SET last_seen=?2, online=1 WHERE node_id=?1",
            params![id.to_hex(), Utc::now().timestamp()],
        )?;
        Ok(())
    }

    // ---- Roles ----

    /// `swarm/<role>` -> model id assignments made through the operator API.
    /// Kept in `kv` so a restart does not silently drop them.
    pub fn model_roles(&self) -> Result<HashMap<String, String>> {
        let conn = self.conn();
        read_model_roles(&conn)
    }

    pub fn set_model_role(&self, role: &str, model: Option<&str>) -> Result<()> {
        let conn = self.conn();
        let mut roles = read_model_roles(&conn)?;
        match model {
            Some(model) => {
                roles.insert(role.to_string(), model.to_string());
            }
            None => {
                roles.remove(role);
            }
        }
        conn.execute(
            "INSERT OR REPLACE INTO kv (k, v) VALUES ('model_roles', ?1)",
            params![serde_json::to_string(&roles)?],
        )?;
        Ok(())
    }

    pub fn upsert_role(&self, role: &str, description: Option<&str>) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO roles (role, description) VALUES (?1, ?2)
             ON CONFLICT(role) DO UPDATE SET description=excluded.description",
            params![role, description],
        )?;
        Ok(())
    }

    pub fn assign_role(&self, node_id: &NodeId, role: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute("INSERT OR IGNORE INTO roles (role) VALUES (?1)", params![role])?;
        conn.execute(
            "INSERT OR REPLACE INTO node_roles (node_id, role) VALUES (?1, ?2)",
            params![node_id.to_hex(), role],
        )?;
        Ok(())
    }

    pub fn revoke_role(&self, node_id: &NodeId, role: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "DELETE FROM node_roles WHERE node_id=?1 AND role=?2",
            params![node_id.to_hex(), role],
        )?;
        Ok(())
    }

    pub fn node_roles(&self, node_id: &NodeId) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT role FROM node_roles WHERE node_id=?1 ORDER BY role")?;
        let rows = stmt.query_map(params![node_id.to_hex()], |r| r.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn set_node_roles(&self, node_id: &NodeId, roles: &[String]) -> Result<()> {
        let conn = self.conn();
        conn.execute("DELETE FROM node_roles WHERE node_id=?1", params![node_id.to_hex()])?;
        for role in roles {
            let trimmed = role.trim();
            if trimmed.is_empty() {
                continue;
            }
            conn.execute("INSERT OR IGNORE INTO roles (role) VALUES (?1)", params![trimmed])?;
            conn.execute(
                "INSERT OR IGNORE INTO node_roles (node_id, role) VALUES (?1, ?2)",
                params![node_id.to_hex(), trimmed],
            )?;
        }
        Ok(())
    }

    pub fn get_node_settings(&self, node_id: &NodeId) -> Result<NodeSettings> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT pinned_models, lock_loaded_model, mcp_allowlist, mcp_denylist, draining, max_concurrency
             FROM node_settings WHERE node_id=?1",
        )?;
        let row = stmt.query_row(params![node_id.to_hex()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<i64>>(5)?,
            ))
        });
        match row {
            Ok((pinned, locked, allow, deny, draining, max_conc)) => Ok(NodeSettings {
                pinned_models: serde_json::from_str(&pinned).unwrap_or_default(),
                lock_loaded_model: locked != 0,
                mcp_allowlist: serde_json::from_str(&allow).unwrap_or_default(),
                mcp_denylist: serde_json::from_str(&deny).unwrap_or_default(),
                draining: draining != 0,
                max_concurrency: max_conc.and_then(|v| usize::try_from(v).ok()),
            }),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(NodeSettings::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save_node_settings(&self, node_id: &NodeId, settings: &NodeSettings) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO node_settings (node_id, pinned_models, lock_loaded_model, mcp_allowlist, mcp_denylist, draining, max_concurrency)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(node_id) DO UPDATE SET
               pinned_models=excluded.pinned_models,
               lock_loaded_model=excluded.lock_loaded_model,
               mcp_allowlist=excluded.mcp_allowlist,
               mcp_denylist=excluded.mcp_denylist,
               draining=excluded.draining,
               max_concurrency=excluded.max_concurrency",
            params![
                node_id.to_hex(),
                serde_json::to_string(&settings.pinned_models)?,
                if settings.lock_loaded_model { 1i64 } else { 0i64 },
                serde_json::to_string(&settings.mcp_allowlist)?,
                serde_json::to_string(&settings.mcp_denylist)?,
                if settings.draining { 1i64 } else { 0i64 },
                settings.max_concurrency.map(|v| v as i64),
            ],
        )?;
        Ok(())
    }

    pub fn add_manual_peer(&self, address: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT OR REPLACE INTO manual_peers (address, added_at) VALUES (?1, ?2)",
            params![address.trim(), Utc::now().timestamp()],
        )?;
        Ok(())
    }

    pub fn manual_peers(&self) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT address FROM manual_peers ORDER BY added_at ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(Into::into)
    }

    // ---- Scheduling config ----

    pub fn set_scheduling_profile(&self, profile: SchedulingProfile) -> Result<()> {
        let conn = self.conn();
        let ser = serde_json::to_string(&profile)?;
        conn.execute(
            "INSERT OR REPLACE INTO kv (k, v) VALUES ('scheduling_profile', ?1)",
            params![ser],
        )?;
        Ok(())
    }

    pub fn get_scheduling_profile(&self) -> Result<Option<SchedulingProfile>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT v FROM kv WHERE k='scheduling_profile'")?;
        let row = stmt.query_row([], |r| r.get::<_, String>(0));
        match row {
            Ok(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Last IDE workspace root the operator selected, if one was saved.
    pub fn current_workspace(&self) -> Result<Option<String>> {
        self.kv_get("ide_workspace_current")
    }

    /// Recent IDE workspace roots, newest first. Capped at 12.
    pub fn recent_workspaces(&self) -> Result<Vec<String>> {
        match self.kv_get("ide_workspace_recent")? {
            Some(raw) => Ok(serde_json::from_str(&raw).unwrap_or_default()),
            None => Ok(Vec::new()),
        }
    }

    /// Remember `path` as the active workspace and move it to the front of recents.
    pub fn remember_workspace(&self, path: &str) -> Result<Vec<String>> {
        let mut recent = self.recent_workspaces()?;
        recent.retain(|existing| existing != path);
        recent.insert(0, path.to_string());
        recent.truncate(12);
        self.kv_set("ide_workspace_current", path)?;
        let ser = serde_json::to_string(&recent)?;
        self.kv_set("ide_workspace_recent", &ser)?;
        Ok(recent)
    }

    fn kv_get(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT v FROM kv WHERE k=?1")?;
        match stmt.query_row(params![key], |r| r.get::<_, String>(0)) {
            Ok(raw) => Ok(Some(raw)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn kv_set(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT OR REPLACE INTO kv (k, v) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    // ---- Historical metrics ----

    pub fn record_metric(
        &self,
        node_id: &NodeId,
        metric: &str,
        value: f64,
        at: i64,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO metrics (node_id, metric, value, recorded_at) VALUES (?1,?2,?3,?4)",
            params![node_id.to_hex(), metric, value, at],
        )?;
        Ok(())
    }

    pub fn record_routing_decision(
        &self,
        request_id: &str,
        model: &str,
        selected_node: &NodeId,
        score: f64,
        reason: &str,
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO routing_log (request_id, model, selected_node, score, reason, decided_at)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                request_id,
                model,
                selected_node.to_hex(),
                score,
                reason,
                Utc::now().timestamp()
            ],
        )?;
        Ok(())
    }

    pub fn save_workflow(&self, id: &str, status: &str, body: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO workflows (id, status, body, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               status = excluded.status,
               body = excluded.body,
               updated_at = excluded.updated_at",
            params![id, status, body, Utc::now().timestamp()],
        )?;
        Ok(())
    }

    pub fn list_workflows(&self, limit: u32) -> Result<Vec<(String, String)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT status, body FROM workflows ORDER BY updated_at DESC LIMIT ?1")?;
        let rows = stmt.query_map(params![limit], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn load_workflow(&self, id: &str) -> Result<Option<(String, String)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT status, body FROM workflows WHERE id = ?1")?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some((row.get(0)?, row.get(1)?)))
        } else {
            Ok(None)
        }
    }

    // ---- Conversations & schema version ----

    pub fn schema_version(&self) -> Result<i64> {
        let conn = self.conn();
        let ver: Option<i64> =
            conn.query_row("SELECT MAX(version) FROM schema_migrations", [], |r| r.get(0))?;
        Ok(ver.unwrap_or(0))
    }

    pub fn list_conversations(&self) -> Result<Vec<StoredConversation>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, title, title_edited, pinned, meta_json, compaction_summary, compacted_count, version, created_at, updated_at
             FROM conversations
             ORDER BY pinned DESC, updated_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, i64>(9)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, title, title_edited, pinned, meta_json, summary, compacted, version, created_at, updated_at) = row?;
            let messages = load_conversation_messages(&conn, &id)?;
            out.push(StoredConversation {
                id,
                title,
                title_edited: title_edited != 0,
                pinned: pinned != 0,
                meta: meta_json.and_then(|s| serde_json::from_str(&s).ok()),
                compaction_summary: summary,
                compacted_count: usize::try_from(compacted).unwrap_or(0),
                version,
                created_at,
                updated_at,
                messages,
            });
        }
        Ok(out)
    }

    pub fn get_conversation(&self, id: &str) -> Result<Option<StoredConversation>> {
        let conn = self.conn();
        read_conversation_tx(&conn, id)
    }

    pub fn upsert_conversation(
        &self,
        conv: &StoredConversation,
        expected_version: Option<i64>,
    ) -> Result<UpsertOutcome> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;

        let existing_version: Option<i64> = {
            let mut stmt = tx.prepare("SELECT version FROM conversations WHERE id = ?1")?;
            match stmt.query_row(params![conv.id], |r| r.get::<_, i64>(0)) {
                Ok(v) => Some(v),
                Err(rusqlite::Error::QueryReturnedNoRows) => None,
                Err(e) => return Err(e.into()),
            }
        };

        let next_version = match existing_version {
            Some(current_ver) => {
                if let Some(exp) = expected_version
                    && exp != current_ver
                    && let Some(current) = read_conversation_tx(&tx, &conv.id)?
                {
                    return Ok(UpsertOutcome::VersionConflict { current });
                }
                current_ver.saturating_add(1)
            }
            None => conv.version.max(1),
        };

        let meta_json = conv
            .meta
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        tx.execute(
            "INSERT INTO conversations (
                 id, title, title_edited, pinned, meta_json, compaction_summary,
                 compacted_count, version, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                 title = excluded.title,
                 title_edited = excluded.title_edited,
                 pinned = excluded.pinned,
                 meta_json = excluded.meta_json,
                 compaction_summary = excluded.compaction_summary,
                 compacted_count = excluded.compacted_count,
                 version = excluded.version,
                 updated_at = excluded.updated_at",
            params![
                conv.id,
                conv.title,
                if conv.title_edited { 1i64 } else { 0i64 },
                if conv.pinned { 1i64 } else { 0i64 },
                meta_json,
                conv.compaction_summary,
                conv.compacted_count as i64,
                next_version,
                conv.created_at,
                conv.updated_at,
            ],
        )?;

        tx.execute(
            "DELETE FROM conversation_messages WHERE conversation_id = ?1",
            params![conv.id],
        )?;
        for (seq, msg) in conv.messages.iter().enumerate() {
            let images_json = if msg.images.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&msg.images)?)
            };
            let metadata_json = msg
                .metadata
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            let created_at = if msg.created_at > 0 {
                msg.created_at
            } else {
                conv.updated_at
            };
            tx.execute(
                "INSERT INTO conversation_messages (
                     conversation_id, seq, role, content, images_json, metadata_json, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    conv.id,
                    seq as i64,
                    msg.role,
                    msg.content,
                    images_json,
                    metadata_json,
                    created_at,
                ],
            )?;
        }

        let saved = read_conversation_tx(&tx, &conv.id)?
            .ok_or_else(|| anyhow::anyhow!("conversation disappeared after upsert"))?;
        tx.commit()?;
        Ok(UpsertOutcome::Saved(saved))
    }

    pub fn delete_conversation(&self, id: &str) -> Result<bool> {
        let conn = self.conn();
        let affected = conn.execute("DELETE FROM conversations WHERE id = ?1", params![id])?;
        Ok(affected > 0)
    }

    pub fn clear_conversations(&self) -> Result<usize> {
        let conn = self.conn();
        let affected = conn.execute("DELETE FROM conversations", [])?;
        Ok(affected)
    }

    pub fn compact_conversation(
        &self,
        id: &str,
        summary: &str,
        keep_recent: usize,
        expected_version: Option<i64>,
    ) -> Result<CompactOutcome> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let Some(existing) = read_conversation_tx(&tx, id)? else {
            return Ok(CompactOutcome::NotFound);
        };
        if let Some(exp) = expected_version
            && exp != existing.version
        {
            return Ok(CompactOutcome::VersionConflict { current: existing });
        }
        let keep = keep_recent.min(existing.messages.len());
        if existing.messages.len() <= keep {
            return Ok(CompactOutcome::NothingToCompact);
        }
        let split_at = existing.messages.len() - keep;
        let compacted_now = split_at;
        let tail = existing.messages[split_at..].to_vec();
        let now = Utc::now().timestamp_millis();

        let mut next_messages = Vec::with_capacity(1 + tail.len());
        next_messages.push(StoredMessage {
            role: "system".into(),
            content: format!("[Compacted conversation summary]\n{}", summary.trim()),
            images: Vec::new(),
            metadata: Some(serde_json::json!({
                "compaction_summary": true,
                "compacted_turns": compacted_now,
            })),
            created_at: now,
        });
        next_messages.extend(tail);

        let next_version = existing.version.saturating_add(1);
        let total_compacted = existing.compacted_count.saturating_add(compacted_now);
        tx.execute(
            "UPDATE conversations
             SET compaction_summary = ?2, compacted_count = ?3, version = ?4, updated_at = ?5
             WHERE id = ?1",
            params![id, summary.trim(), total_compacted as i64, next_version, now],
        )?;
        tx.execute(
            "DELETE FROM conversation_messages WHERE conversation_id = ?1",
            params![id],
        )?;
        for (seq, msg) in next_messages.iter().enumerate() {
            let images_json = if msg.images.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&msg.images)?)
            };
            let metadata_json = msg
                .metadata
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            tx.execute(
                "INSERT INTO conversation_messages (
                     conversation_id, seq, role, content, images_json, metadata_json, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    id,
                    seq as i64,
                    msg.role,
                    msg.content,
                    images_json,
                    metadata_json,
                    if msg.created_at > 0 { msg.created_at } else { now },
                ],
            )?;
        }

        let updated = read_conversation_tx(&tx, id)?
            .ok_or_else(|| anyhow::anyhow!("conversation disappeared during compaction"))?;
        tx.commit()?;
        Ok(CompactOutcome::Compacted(updated))
    }

    // ---- Workspace memories (repo-memory ledger) ----

    pub fn upsert_memory(&self, memory: &MemoryRecord) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO memories
                 (id, workspace, kind, title, body, tags, pinned, content_hash,
                  last_synced_hash, last_synced_at, sync_source, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
             ON CONFLICT(id) DO UPDATE SET
                 workspace        = excluded.workspace,
                 kind             = excluded.kind,
                 title            = excluded.title,
                 body             = excluded.body,
                 tags             = excluded.tags,
                 pinned           = excluded.pinned,
                 content_hash     = excluded.content_hash,
                 last_synced_hash = excluded.last_synced_hash,
                 last_synced_at   = excluded.last_synced_at,
                 sync_source      = excluded.sync_source,
                 updated_at       = excluded.updated_at",
            params![
                memory.id,
                memory.workspace,
                memory.kind,
                memory.title,
                memory.body,
                memory.tags.join(","),
                i64::from(memory.pinned),
                memory.content_hash,
                memory.last_synced_hash,
                memory.last_synced_at,
                memory.sync_source,
                memory.created_at,
                memory.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_memory(&self, id: &str) -> Result<Option<MemoryRecord>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {MEMORY_COLUMNS} FROM memories WHERE id = ?1"
        ))?;
        let mut rows = stmt.query_map(params![id], row_to_memory)?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    pub fn find_workspace_memory_by_title(
        &self,
        workspace: &str,
        title: &str,
    ) -> Result<Option<MemoryRecord>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {MEMORY_COLUMNS} FROM memories
             WHERE workspace = ?1 AND title = ?2 LIMIT 1"
        ))?;
        let mut rows = stmt.query_map(params![workspace, title], row_to_memory)?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    /// Pinned first, then `kind`, `title`, `id`, as the ledger codec writes them.
    pub fn list_workspace_memories(
        &self,
        workspace: &str,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<MemoryRecord>, usize)> {
        let conn = self.conn();
        let total: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memories WHERE workspace = ?1",
            params![workspace],
            |r| r.get(0),
        )?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {MEMORY_COLUMNS} FROM memories
             WHERE workspace = ?1
             ORDER BY pinned DESC, kind ASC, title ASC, id ASC
             LIMIT ?2 OFFSET ?3"
        ))?;
        let rows = stmt
            .query_map(params![workspace, limit as i64, offset as i64], row_to_memory)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok((rows, total as usize))
    }

    pub fn delete_memory(&self, id: &str) -> Result<bool> {
        let conn = self.conn();
        let removed = conn.execute("DELETE FROM memories WHERE id = ?1", params![id])?;
        Ok(removed > 0)
    }

    /// FTS5 lookup scoped to one workspace. An empty query falls back to the
    /// normal ranked listing instead of matching nothing.
    pub fn search_workspace_memories(
        &self,
        workspace: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>> {
        let match_expr = sanitize_fts_query(query);
        if match_expr.is_empty() {
            return Ok(self.list_workspace_memories(workspace, limit, 0)?.0);
        }
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM memories m
             JOIN memories_fts f ON f.rowid = m.rowid
             WHERE m.workspace = ?1 AND memories_fts MATCH ?2
             ORDER BY bm25(memories_fts), m.pinned DESC
             LIMIT ?3",
            MEMORY_COLUMNS
                .split(", ")
                .map(|c| format!("m.{c}"))
                .collect::<Vec<_>>()
                .join(", ")
        ))?;
        let rows = stmt
            .query_map(params![workspace, match_expr, limit as i64], row_to_memory)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Record that this exact content now lives on disk, so a later import can
    /// tell a daemon write from an external edit.
    pub fn mark_memory_synced(&self, id: &str, hash: &str, at: i64) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE memories SET last_synced_hash = ?2, last_synced_at = ?3 WHERE id = ?1",
            params![id, hash, at],
        )?;
        Ok(())
    }

    pub fn memory_sync_config(&self, workspace: &str) -> Result<MemorySyncConfig> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT workspace, auto_sync_enabled, agents_md_enabled, last_synced_at,
                    state, conflict_count, last_digest_hash
             FROM memory_sync_config WHERE workspace = ?1",
        )?;
        let mut rows = stmt.query_map(params![workspace], |row| {
            Ok(MemorySyncConfig {
                workspace: row.get(0)?,
                auto_sync_enabled: row.get::<_, i64>(1)? != 0,
                agents_md_enabled: row.get::<_, i64>(2)? != 0,
                last_synced_at: row.get(3)?,
                state: row.get(4)?,
                conflict_count: row.get(5)?,
                last_digest_hash: row.get(6)?,
            })
        })?;
        match rows.next() {
            Some(row) => Ok(row?),
            None => Ok(MemorySyncConfig::new(workspace)),
        }
    }

    pub fn set_memory_sync_config(&self, config: &MemorySyncConfig) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO memory_sync_config
                 (workspace, auto_sync_enabled, agents_md_enabled, last_synced_at,
                  state, conflict_count, last_digest_hash, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(workspace) DO UPDATE SET
                 auto_sync_enabled = excluded.auto_sync_enabled,
                 agents_md_enabled = excluded.agents_md_enabled,
                 last_synced_at    = excluded.last_synced_at,
                 state             = excluded.state,
                 conflict_count    = excluded.conflict_count,
                 last_digest_hash  = excluded.last_digest_hash,
                 updated_at        = excluded.updated_at",
            params![
                config.workspace,
                i64::from(config.auto_sync_enabled),
                i64::from(config.agents_md_enabled),
                config.last_synced_at,
                config.state,
                config.conflict_count,
                config.last_digest_hash,
                Utc::now().timestamp_millis(),
            ],
        )?;
        Ok(())
    }

    pub fn record_tombstone(&self, memory: &MemoryRecord) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO memory_tombstones (workspace, id, title, content_hash, deleted_at)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(workspace, id) DO UPDATE SET
                 title        = excluded.title,
                 content_hash = excluded.content_hash,
                 deleted_at   = excluded.deleted_at",
            params![
                memory.workspace,
                memory.id,
                memory.title,
                memory.content_hash,
                Utc::now().timestamp_millis(),
            ],
        )?;
        Ok(())
    }

    pub fn tombstone(&self, workspace: &str, id: &str) -> Result<Option<MemoryTombstone>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT workspace, id, title, content_hash, deleted_at
             FROM memory_tombstones WHERE workspace = ?1 AND id = ?2",
        )?;
        let mut rows = stmt.query_map(params![workspace, id], |row| {
            Ok(MemoryTombstone {
                workspace: row.get(0)?,
                id: row.get(1)?,
                title: row.get(2)?,
                content_hash: row.get(3)?,
                deleted_at: row.get(4)?,
            })
        })?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    pub fn list_tombstones(&self, workspace: &str) -> Result<Vec<MemoryTombstone>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT workspace, id, title, content_hash, deleted_at
             FROM memory_tombstones WHERE workspace = ?1 ORDER BY deleted_at ASC",
        )?;
        let rows = stmt
            .query_map(params![workspace], |row| {
                Ok(MemoryTombstone {
                    workspace: row.get(0)?,
                    id: row.get(1)?,
                    title: row.get(2)?,
                    content_hash: row.get(3)?,
                    deleted_at: row.get(4)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn clear_tombstone(&self, workspace: &str, id: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "DELETE FROM memory_tombstones WHERE workspace = ?1 AND id = ?2",
            params![workspace, id],
        )?;
        Ok(())
    }

    // ---- W3C trace spans ----

    /// Write one span. A repeated `(trace_id, span_id)` overwrites the earlier row.
    pub fn insert_span(&self, span: &SpanRecord) -> Result<()> {
        let attributes_json = span.attributes.as_ref().map(|v| v.to_string());
        let conn = self.conn();
        conn.execute(
            "INSERT INTO trace_spans
                 (trace_id, span_id, parent_span_id, name, node_id, caller_identity,
                  status, start_ms, duration_ms, attributes_json, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
             ON CONFLICT(trace_id, span_id) DO UPDATE SET
                 parent_span_id  = excluded.parent_span_id,
                 name            = excluded.name,
                 node_id         = excluded.node_id,
                 caller_identity = excluded.caller_identity,
                 status          = excluded.status,
                 start_ms        = excluded.start_ms,
                 duration_ms     = excluded.duration_ms,
                 attributes_json = excluded.attributes_json",
            params![
                span.trace_id,
                span.span_id,
                span.parent_span_id,
                span.name,
                span.node_id,
                span.caller_identity,
                span.status,
                span.start_ms,
                span.duration_ms,
                attributes_json,
                Utc::now().timestamp_millis(),
            ],
        )?;
        Ok(())
    }

    /// Newest traces first, one summary row per trace, plus the unpaged total.
    pub fn list_trace_summaries(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<TraceSummary>, usize)> {
        let conn = self.conn();
        let total: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT trace_id) FROM trace_spans",
            [],
            |r| r.get(0),
        )?;
        let mut stmt = conn.prepare(
            "SELECT g.trace_id,
                    g.started,
                    g.ended - g.started AS duration_ms,
                    g.span_count,
                    COALESCE(r.name, '') AS root_name,
                    COALESCE(r.status, 'ok') AS root_status,
                    r.node_id,
                    r.caller_identity,
                    (SELECT COUNT(*) FROM trace_spans e
                      WHERE e.trace_id = g.trace_id AND e.status = 'error') AS errors
             FROM (
                 SELECT trace_id,
                        MIN(start_ms) AS started,
                        MAX(start_ms + duration_ms) AS ended,
                        COUNT(*) AS span_count
                 FROM trace_spans
                 GROUP BY trace_id
             ) g
             LEFT JOIN trace_spans r
                    ON r.trace_id = g.trace_id
                   AND r.span_id = (
                       SELECT p.span_id FROM trace_spans p
                       WHERE p.trace_id = g.trace_id AND p.parent_span_id IS NULL
                       ORDER BY p.start_ms ASC LIMIT 1
                   )
             ORDER BY g.started DESC
             LIMIT ?1 OFFSET ?2",
        )?;
        let rows = stmt.query_map(
            params![
                i64::try_from(limit).unwrap_or(i64::MAX),
                i64::try_from(offset).unwrap_or(i64::MAX)
            ],
            |r| {
                let errors: i64 = r.get(8)?;
                let root_status: String = r.get(5)?;
                Ok(TraceSummary {
                    trace_id: r.get(0)?,
                    root_name: r.get(4)?,
                    started_at_ms: r.get(1)?,
                    duration_ms: r.get::<_, i64>(2)?.max(0),
                    span_count: usize::try_from(r.get::<_, i64>(3)?).unwrap_or(0),
                    status: if errors > 0 {
                        "error".to_string()
                    } else if root_status.is_empty() {
                        "ok".to_string()
                    } else {
                        root_status
                    },
                    node_id: r.get(6)?,
                    caller_identity: r.get(7)?,
                })
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok((out, usize::try_from(total).unwrap_or(0)))
    }

    /// Every span of one trace, ordered by start time.
    pub fn list_spans(&self, trace_id: &str) -> Result<Vec<SpanRecord>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT trace_id, span_id, parent_span_id, name, node_id, caller_identity,
                    status, start_ms, duration_ms, attributes_json
             FROM trace_spans
             WHERE trace_id = ?1
             ORDER BY start_ms ASC, span_id ASC",
        )?;
        let rows = stmt.query_map(params![trace_id], |r| {
            Ok(SpanRecord {
                trace_id: r.get(0)?,
                span_id: r.get(1)?,
                parent_span_id: r.get(2)?,
                name: r.get(3)?,
                node_id: r.get(4)?,
                caller_identity: r.get(5)?,
                status: r.get(6)?,
                start_ms: r.get(7)?,
                duration_ms: r.get(8)?,
                attributes: r
                    .get::<_, Option<String>>(9)?
                    .and_then(|s| serde_json::from_str(&s).ok()),
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Drop the oldest traces past `max_traces` and every trace whose newest
    /// span is older than `cutoff_ms`. Returns the number of traces removed.
    pub fn prune_traces(&self, max_traces: usize, cutoff_ms: i64) -> Result<usize> {
        let conn = self.conn();
        let mut removed = 0usize;

        if max_traces != usize::MAX {
            let distinct: i64 = conn.query_row(
                "SELECT COUNT(DISTINCT trace_id) FROM trace_spans",
                [],
                |r| r.get(0),
            )?;
            let keep = i64::try_from(max_traces).unwrap_or(i64::MAX);
            if distinct > keep {
                removed += usize::try_from(distinct - keep).unwrap_or(0);
                conn.execute(
                    "DELETE FROM trace_spans WHERE trace_id IN (
                         SELECT trace_id FROM (
                             SELECT trace_id, MAX(start_ms) AS last
                             FROM trace_spans
                             GROUP BY trace_id
                             ORDER BY last DESC
                             LIMIT -1 OFFSET ?1
                         )
                     )",
                    params![keep],
                )?;
            }
        }

        let expired: i64 = conn.query_row(
            "SELECT COUNT(*) FROM (
                 SELECT trace_id, MAX(start_ms) AS last
                 FROM trace_spans
                 GROUP BY trace_id
                 HAVING last < ?1
             )",
            params![cutoff_ms],
            |r| r.get(0),
        )?;
        if expired > 0 {
            removed += usize::try_from(expired).unwrap_or(0);
            conn.execute(
                "DELETE FROM trace_spans WHERE trace_id IN (
                     SELECT trace_id FROM (
                         SELECT trace_id, MAX(start_ms) AS last
                         FROM trace_spans
                         GROUP BY trace_id
                     )
                     WHERE last < ?1
                 )",
                params![cutoff_ms],
            )?;
        }

        Ok(removed)
    }
}

fn load_conversation_messages(conn: &Connection, id: &str) -> Result<Vec<StoredMessage>> {
    let mut stmt = conn.prepare(
        "SELECT role, content, images_json, metadata_json, created_at
         FROM conversation_messages
         WHERE conversation_id = ?1
         ORDER BY seq ASC",
    )?;
    let rows = stmt.query_map(params![id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, i64>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (role, content, images_json, metadata_json, created_at) = row?;
        let images = images_json
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .unwrap_or_default();
        let metadata = metadata_json.and_then(|s| serde_json::from_str(&s).ok());
        out.push(StoredMessage {
            role,
            content,
            images,
            metadata,
            created_at,
        });
    }
    Ok(out)
}

fn read_conversation_tx(conn: &Connection, id: &str) -> Result<Option<StoredConversation>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, title_edited, pinned, meta_json, compaction_summary, compacted_count, version, created_at, updated_at
         FROM conversations
         WHERE id = ?1",
    )?;
    let mut rows = stmt.query(params![id])?;
    let Some(r) = rows.next()? else {
        return Ok(None);
    };
    let cid: String = r.get(0)?;
    let title: String = r.get(1)?;
    let title_edited: i64 = r.get(2)?;
    let pinned: i64 = r.get(3)?;
    let meta_json: Option<String> = r.get(4)?;
    let compaction_summary: Option<String> = r.get(5)?;
    let compacted_count: i64 = r.get(6)?;
    let version: i64 = r.get(7)?;
    let created_at: i64 = r.get(8)?;
    let updated_at: i64 = r.get(9)?;
    let messages = load_conversation_messages(conn, &cid)?;
    Ok(Some(StoredConversation {
        id: cid,
        title,
        title_edited: title_edited != 0,
        pinned: pinned != 0,
        meta: meta_json.and_then(|s| serde_json::from_str(&s).ok()),
        compaction_summary,
        compacted_count: usize::try_from(compacted_count).unwrap_or(0),
        version,
        created_at,
        updated_at,
        messages,
    }))
}

fn read_model_roles(conn: &Connection) -> Result<HashMap<String, String>> {
    let mut stmt = conn.prepare("SELECT v FROM kv WHERE k='model_roles'")?;
    let row = stmt.query_row([], |r| r.get::<_, String>(0));
    let raw = match row {
        Ok(raw) => raw,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(HashMap::new()),
        Err(e) => return Err(e.into()),
    };
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_enables_wal_and_pragmas() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = Store::open(&path).unwrap();
        let conn = store.conn();
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        let fk: i64 = conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0)).unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        assert_eq!(fk, 1);
    }

    #[test]
    fn store_node_and_trust() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = Store::open(&path).unwrap();
        let id = NodeId::from_bytes([1u8; 32]);
        store
            .upsert_node(&id, "alpha", "linux", "x86_64", TrustState::Unknown)
            .unwrap();
        store.set_node_trust(&id, TrustState::Trusted).unwrap();
        store.touch_node(&id).unwrap();
        assert_eq!(store.node_trust(&id).unwrap(), Some(TrustState::Trusted));
    }

    #[test]
    fn store_roles_and_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = Store::open(&path).unwrap();
        let id = NodeId::from_bytes([2u8; 32]);
        store
            .upsert_node(&id, "beta", "linux", "x86_64", TrustState::Unknown)
            .unwrap();
        store.upsert_role("swarm/coder", Some("coding tasks")).unwrap();
        store.assign_role(&id, "swarm/coder").unwrap();
        store.set_model_role("coder", Some("qwen-2.5-coder")).unwrap();
        assert_eq!(
            store.model_roles().unwrap().get("coder").map(String::as_str),
            Some("qwen-2.5-coder")
        );
        store
            .set_scheduling_profile(SchedulingProfile::ModelAffinity)
            .unwrap();
        let got = store.get_scheduling_profile().unwrap();
        assert!(matches!(got, Some(SchedulingProfile::ModelAffinity)));
    }

    #[test]
    fn record_metrics_and_prune() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = Store::open(&path).unwrap();
        let id = NodeId::from_bytes([3u8; 32]);
        store
            .upsert_node(&id, "gamma", "linux", "x86_64", TrustState::Unknown)
            .unwrap();
        store
            .record_metric(&id, "tokens_per_sec", 42.5, Utc::now().timestamp())
            .unwrap();
        for i in 0..5 {
            store
                .record_routing_decision(&format!("req-{i}"), "llama-3.1-8b", &id, 0.92, "affinity")
                .unwrap();
        }
        store.prune_routing_log(2).unwrap();
        let count: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM routing_log", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn peer_endpoints_round_trip_and_clear() {
        use crate::discovery::interfaces::NetworkType;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        let id = NodeId::from_bytes([9u8; 32]);
        store
            .upsert_peer_endpoint(
                &id,
                "10.0.0.9".parse().unwrap(),
                8080,
                1234,
                0,
                Some("eth0"),
                NetworkType::Ethernet,
                true,
                Some("peer.tailnet.ts.net"),
            )
            .unwrap();
        store
            .upsert_peer_endpoint(
                &id,
                "192.168.1.9".parse().unwrap(),
                8080,
                1234,
                0,
                Some("wlan0"),
                NetworkType::Wifi,
                false,
                None,
            )
            .unwrap();
        let eps = store.peer_endpoints(&id).unwrap();
        assert_eq!(eps.len(), 2);
        assert!(eps[0].verified);
        assert_eq!(eps[0].network_type, NetworkType::Ethernet);
        assert_eq!(eps[0].host_label.as_deref(), Some("peer.tailnet.ts.net"));
        store
            .remove_peer_endpoint(&id, "192.168.1.9".parse().unwrap(), 8080)
            .unwrap();
        assert_eq!(store.peer_endpoints(&id).unwrap().len(), 1);
        store.clear_peer_endpoints(&id).unwrap();
        assert!(store.peer_endpoints(&id).unwrap().is_empty());
    }

    fn sample_conv(id: &str, msgs: Vec<(&str, &str)>) -> StoredConversation {
        StoredConversation {
            id: id.into(),
            title: format!("Chat {id}"),
            title_edited: false,
            pinned: false,
            meta: Some(serde_json::json!({"model": "qwen", "runMode": "direct"})),
            compaction_summary: None,
            compacted_count: 0,
            version: 1,
            created_at: 1000,
            updated_at: 2000,
            messages: msgs
                .into_iter()
                .enumerate()
                .map(|(i, (role, content))| StoredMessage {
                    role: role.into(),
                    content: content.into(),
                    images: Vec::new(),
                    metadata: Some(serde_json::json!({"turn": i})),
                    created_at: 1000 + i as i64,
                })
                .collect(),
        }
    }

    #[test]
    fn conversation_create_retrieve_and_message_ordering() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        let conv = sample_conv(
            "c1",
            vec![
                ("user", "first"),
                ("assistant", "second"),
                ("user", "third"),
                ("assistant", "fourth"),
            ],
        );
        let UpsertOutcome::Saved(saved) = store.upsert_conversation(&conv, None).unwrap() else {
            panic!("expected saved");
        };
        assert_eq!(saved.version, 1);
        assert_eq!(saved.messages.len(), 4);

        let loaded = store.get_conversation("c1").unwrap().unwrap();
        let contents: Vec<&str> = loaded.messages.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(contents, vec!["first", "second", "third", "fourth"]);
    }

    #[test]
    fn conversation_updates_version_conflicts_and_deletion_cascade() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        let mut conv = sample_conv("c2", vec![("user", "hi")]);
        let UpsertOutcome::Saved(saved1) = store.upsert_conversation(&conv, None).unwrap() else {
            panic!("expected saved");
        };
        assert_eq!(saved1.version, 1);

        conv.title = "Updated".into();
        conv.title_edited = true;
        conv.messages.push(StoredMessage {
            role: "assistant".into(),
            content: "hello".into(),
            images: Vec::new(),
            metadata: None,
            created_at: 1005,
        });
        let UpsertOutcome::Saved(saved2) = store.upsert_conversation(&conv, Some(1)).unwrap() else {
            panic!("expected saved v2");
        };
        assert_eq!(saved2.version, 2);
        assert_eq!(saved2.title, "Updated");

        // Stale expected_version=1 must yield VersionConflict without overwriting v2.
        let conflict = store.upsert_conversation(&conv, Some(1)).unwrap();
        assert!(matches!(conflict, UpsertOutcome::VersionConflict { current } if current.version == 2));

        assert!(store.delete_conversation("c2").unwrap());
        assert!(store.get_conversation("c2").unwrap().is_none());
        let orphan_msgs: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM conversation_messages WHERE conversation_id = 'c2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan_msgs, 0);
    }

    #[test]
    fn conversation_persists_across_store_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        {
            let store = Store::open(&path).unwrap();
            let conv = sample_conv("persist-1", vec![("user", "remember me")]);
            store.upsert_conversation(&conv, None).unwrap();
        }
        let reopened = Store::open(&path).unwrap();
        let list = reopened.list_conversations().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "persist-1");
        assert_eq!(list[0].messages[0].content, "remember me");
    }

    #[test]
    fn schema_migration_from_legacy_db_is_idempotent_and_preserves_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE nodes (
                    node_id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    os TEXT NOT NULL,
                    arch TEXT NOT NULL,
                    trust INTEGER NOT NULL DEFAULT 0,
                    online INTEGER NOT NULL DEFAULT 1,
                    last_seen INTEGER NOT NULL,
                    hardware TEXT
                );
                INSERT INTO nodes (node_id, name, os, arch, trust, online, last_seen)
                VALUES ('abc', 'legacy-node', 'linux', 'x86_64', 1, 1, 42);",
            )
            .unwrap();
        }
        let store1 = Store::open(&path).unwrap();
        assert_eq!(store1.schema_version().unwrap(), MIGRATIONS.len() as i64);
        let name: String = store1
            .conn()
            .query_row("SELECT name FROM nodes WHERE node_id = 'abc'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "legacy-node");
        drop(store1);

        // Re-opening runs migrations idempotently without errors or duplicate rows.
        let store2 = Store::open(&path).unwrap();
        assert_eq!(store2.schema_version().unwrap(), MIGRATIONS.len() as i64);
        let mig_count: i64 = store2
            .conn()
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mig_count, MIGRATIONS.len() as i64);
    }

    #[test]
    fn memories_round_trip_rank_fts_and_sync_config() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("mem.db")).unwrap();
        let now = Utc::now().timestamp_millis();
        let rec = |id: &str, kind: &str, title: &str, body: &str, pinned: bool| MemoryRecord {
            id: id.into(),
            workspace: "/w".into(),
            kind: kind.into(),
            title: title.into(),
            body: body.into(),
            tags: vec!["build".into()],
            pinned,
            content_hash: MemoryRecord::compute_content_hash(
                kind,
                title,
                body,
                &["build".to_string()],
            ),
            last_synced_hash: None,
            last_synced_at: None,
            sync_source: "api".into(),
            created_at: now,
            updated_at: now,
        };

        store
            .upsert_memory(&rec("b", "semantic", "Zeta", "runs the tests", false))
            .unwrap();
        store
            .upsert_memory(&rec("a", "procedural", "Alpha", "cargo build", true))
            .unwrap();

        let (rows, total) = store.list_workspace_memories("/w", 10, 0).unwrap();
        assert_eq!(total, 2);
        assert_eq!(rows.first().map(|m| m.id.as_str()), Some("a"));
        assert!(rows[0].pinned);

        let hits = store.search_workspace_memories("/w", "cargo", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Alpha");
        // Hostile FTS syntax is stripped, never a SQL error.
        assert!(store.search_workspace_memories("/w", "\"*(", 10).is_ok());

        let fresh = store.memory_sync_config("/w").unwrap();
        assert_eq!(fresh.state, "uninitialized");
        assert!(fresh.auto_sync_enabled && fresh.agents_md_enabled);
        let mut saved = fresh.clone();
        saved.state = "conflict".into();
        saved.conflict_count = 2;
        store.set_memory_sync_config(&saved).unwrap();
        let reloaded = store.memory_sync_config("/w").unwrap();
        assert_eq!(reloaded.conflict_count, 2);
        assert_eq!(reloaded.state, "conflict");

        // A delete also drops the FTS row through the trigger.
        assert!(store.delete_memory("a").unwrap());
        assert!(!store.delete_memory("a").unwrap());
        assert!(store
            .search_workspace_memories("/w", "cargo", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn failed_migration_rolls_back_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mig_fail.db");
        let store = Store::open(&path).unwrap();
        let baseline = store.schema_version().unwrap();
        assert_eq!(baseline, MIGRATIONS.len() as i64);

        let bad_migrations = [Migration {
            version: baseline + 1,
            name: "broken_migration",
            sql: "CREATE TABLE tmp_should_rollback (id INTEGER PRIMARY KEY); INVALID SQL SYNTAX HERE;",
        }];
        {
            let mut conn = store.conn();
            assert!(apply_migrations(&mut conn, &bad_migrations).is_err());
        }
        assert_eq!(store.schema_version().unwrap(), baseline);
        let table_exists: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='tmp_should_rollback'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(table_exists, 0);
    }

    #[test]
    fn concurrent_conversation_updates_do_not_corrupt_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("concurrent.db")).unwrap());
        store
            .upsert_conversation(&sample_conv("shared", vec![("user", "init")]), None)
            .unwrap();

        let mut handles = Vec::new();
        for worker in 0..8 {
            let store_c = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                for step in 0..5 {
                    let mut conv = store_c.get_conversation("shared").unwrap().unwrap();
                    conv.messages.push(StoredMessage {
                        role: "user".into(),
                        content: format!("w{worker}-s{step}"),
                        images: Vec::new(),
                        metadata: None,
                        created_at: 2000 + step,
                    });
                    conv.updated_at += 1;
                    let _ = store_c.upsert_conversation(&conv, Some(conv.version)).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let final_conv = store.get_conversation("shared").unwrap().unwrap();
        assert!(final_conv.version >= 2);
        assert!(!final_conv.messages.is_empty());
    }

    #[test]
    fn compact_conversation_summarizes_older_turns_and_keeps_recent() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("compact.db")).unwrap();
        let conv = sample_conv(
            "cmp",
            vec![
                ("user", "m1"),
                ("assistant", "m2"),
                ("user", "m3"),
                ("assistant", "m4"),
                ("user", "m5"),
                ("assistant", "m6"),
            ],
        );
        store.upsert_conversation(&conv, None).unwrap();

        let CompactOutcome::Compacted(after) = store
            .compact_conversation("cmp", "Earlier work covered m1-m4.", 2, Some(1))
            .unwrap()
        else {
            panic!("expected compacted outcome");
        };
        assert_eq!(after.version, 2);
        assert_eq!(after.compacted_count, 4);
        assert_eq!(after.compaction_summary.as_deref(), Some("Earlier work covered m1-m4."));
        assert_eq!(after.messages.len(), 3);
        assert_eq!(after.messages[0].role, "system");
        assert!(after.messages[0].content.contains("Earlier work covered m1-m4."));
        assert_eq!(after.messages[1].content, "m5");
        assert_eq!(after.messages[2].content, "m6");
    }
}
