//! SQLite-backed persistent storage.
//!
//! Persists node identities, configurations, role assignments, model metadata,
//! scheduling settings, trusted-node lists, and historical performance metrics.

use crate::config::SchedulingProfile;
use crate::identity::{NodeId, TrustState};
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

/// Wrapper around a synchronous SQLite connection for use from async tasks.
pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).context("creating store directory")?;
        }
        let conn = Connection::open(path).context("opening sqlite database")?;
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
    ) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO peer_endpoints (
                 node_id, address, api_port, inference_port, rpc_port,
                 interface_name, network_type, verified, last_seen
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(node_id, address, api_port) DO UPDATE SET
                 inference_port = excluded.inference_port,
                 rpc_port = excluded.rpc_port,
                 interface_name = COALESCE(excluded.interface_name, peer_endpoints.interface_name),
                 network_type = excluded.network_type,
                 verified = MAX(peer_endpoints.verified, excluded.verified),
                 last_seen = excluded.last_seen",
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
            "SELECT address, api_port, inference_port, rpc_port, interface_name, network_type, verified, last_seen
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
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (addr_str, api_port, inf_port, rpc_port, iface, net_str, verified, last_seen) = row?;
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
            )
            .unwrap();
        let eps = store.peer_endpoints(&id).unwrap();
        assert_eq!(eps.len(), 2);
        assert!(eps[0].verified);
        assert_eq!(eps[0].network_type, NetworkType::Ethernet);
        store
            .remove_peer_endpoint(&id, "192.168.1.9".parse().unwrap(), 8080)
            .unwrap();
        assert_eq!(store.peer_endpoints(&id).unwrap().len(), 1);
        store.clear_peer_endpoints(&id).unwrap();
        assert!(store.peer_endpoints(&id).unwrap().is_empty());
    }
}
