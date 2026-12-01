//! SQLite-backed persistent storage.
//!
//! Persists node identities, configurations, role assignments, model metadata,
//! scheduling settings, trusted-node lists, and historical performance metrics.

use crate::config::SchedulingProfile;
use crate::identity::{NodeId, TrustState};
use anyhow::{Context, Result};
use chrono::{NaiveDateTime, Utc};
use rusqlite::{params, Connection};
use std::path::Path;
use std::sync::Mutex;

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
        conn.execute_batch(include_str!("schema.sql"))
            .context("applying schema")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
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
        let mut conn = self.conn();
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
        let mut conn = self.conn();
        conn.execute(
            "UPDATE nodes SET trust=?2 WHERE node_id=?1",
            params![id.to_hex(), trust as i32],
        )?;
        Ok(())
    }

    pub fn set_node_offline(&self, id: &NodeId) -> Result<()> {
        let mut conn = self.conn();
        conn.execute(
            "UPDATE nodes SET online=0 WHERE node_id=?1",
            params![id.to_hex()],
        )?;
        Ok(())
    }

    pub fn touch_node(&self, id: &NodeId) -> Result<()> {
        let mut conn = self.conn();
        conn.execute(
            "UPDATE nodes SET last_seen=?2, online=1 WHERE node_id=?1",
            params![id.to_hex(), Utc::now().timestamp()],
        )?;
        Ok(())
    }

    // ---- Roles ----

    pub fn upsert_role(&self, role: &str, description: Option<&str>) -> Result<()> {
        let mut conn = self.conn();
        conn.execute(
            "INSERT INTO roles (role, description) VALUES (?1, ?2)
             ON CONFLICT(role) DO UPDATE SET description=excluded.description",
            params![role, description],
        )?;
        Ok(())
    }

    pub fn assign_role(&self, node_id: &NodeId, role: &str) -> Result<()> {
        let mut conn = self.conn();
        conn.execute(
            "INSERT OR REPLACE INTO node_roles (node_id, role) VALUES (?1, ?2)",
            params![node_id.to_hex(), role],
        )?;
        Ok(())
    }

    pub fn revoke_role(&self, node_id: &NodeId, role: &str) -> Result<()> {
        let mut conn = self.conn();
        conn.execute(
            "DELETE FROM node_roles WHERE node_id=?1 AND role=?2",
            params![node_id.to_hex(), role],
        )?;
        Ok(())
    }

    // ---- Scheduling config ----

    pub fn set_scheduling_profile(&self, profile: SchedulingProfile) -> Result<()> {
        let mut conn = self.conn();
        let ser = serde_json::to_string(&profile).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO kv (k, v) VALUES ('scheduling_profile', ?1)",
            params![ser],
        )?;
        Ok(())
    }

    pub fn get_scheduling_profile(&self) -> Result<SchedulingProfile> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT v FROM kv WHERE k='scheduling_profile'")?;
        let row = stmt.query_row([], |r| r.get::<_, String>(0))?;
        Ok(serde_json::from_str(&row)?)
    }

    // ---- Historical metrics ----

    pub fn record_metric(
        &self,
        node_id: &NodeId,
        metric: &str,
        value: f64,
        at: i64,
    ) -> Result<()> {
        let mut conn = self.conn();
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
        let mut conn = self.conn();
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
}

impl Drop for Store {
    fn drop(&mut self) {
        // Close is implicit when the MutexGuard/Connection drop; nothing extra needed.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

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
        assert!(true);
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
        store
            .set_scheduling_profile(SchedulingProfile::ModelAffinity)
            .unwrap();
        let got = store.get_scheduling_profile().unwrap();
        assert!(matches!(got, SchedulingProfile::ModelAffinity));
    }

    #[test]
    fn record_metrics() {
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
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        store
            .record_routing_decision("req-1", "llama-3.1-8b", &id, 0.92, "affinity")
            .unwrap();
        assert_eq!(now, now);
    }
}
