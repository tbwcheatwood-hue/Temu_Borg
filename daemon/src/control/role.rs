//! Runtime coordinator/worker role for one node.
//!
//! The role is held in a `RwLock` plus a `tokio::sync::watch` channel so
//! coordinator-only work reacts at once, without restarting the process. The
//! startup value comes from `node.mode`; a forced change is written back to the
//! active TOML file atomically.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;
use tokio::sync::watch;

/// What this node does for the swarm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NodeMode {
    /// Full swarm coordination: multi-node routing and pipeline execution.
    #[default]
    Coordinator,
    /// Local gateway, telemetry, local MCP host and terminals only.
    Worker,
}

impl NodeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            NodeMode::Coordinator => "coordinator",
            NodeMode::Worker => "worker",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "coordinator" => Some(NodeMode::Coordinator),
            "worker" => Some(NodeMode::Worker),
            _ => None,
        }
    }
}

impl fmt::Display for NodeMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for NodeMode {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        NodeMode::parse(s).ok_or_else(|| format!("unknown node mode '{s}'"))
    }
}

/// One peer that advertises coordinator mode, as served to the console.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolePeer {
    pub node_id: String,
    pub name: String,
    pub hostname: String,
    pub tailscale_ip: Option<String>,
}

/// The first online peer that already acts as a coordinator, if any.
pub fn conflicting_coordinator(peers: &[RolePeer]) -> Option<&RolePeer> {
    peers.first()
}

/// True when a demotion would cut work that is still running.
pub fn demotion_blocked(in_flight_requests: usize, active_pipelines: usize) -> bool {
    in_flight_requests > 0 || active_pipelines > 0
}

struct RoleInner {
    mode: RwLock<NodeMode>,
    tx: watch::Sender<NodeMode>,
    config_path: RwLock<Option<PathBuf>>,
    persisted: AtomicBool,
}

/// Cloneable runtime role. Clones share one watch channel and one mode lock.
#[derive(Clone)]
pub struct NodeRoleHandle {
    inner: std::sync::Arc<RoleInner>,
}

impl NodeRoleHandle {
    pub fn new(mode: NodeMode, config_path: Option<PathBuf>) -> Self {
        let (tx, _) = watch::channel(mode);
        let persisted = config_path.is_some();
        Self {
            inner: std::sync::Arc::new(RoleInner {
                mode: RwLock::new(mode),
                tx,
                config_path: RwLock::new(config_path),
                persisted: AtomicBool::new(persisted),
            }),
        }
    }

    pub fn mode(&self) -> NodeMode {
        *self.inner.mode.read().unwrap()
    }

    pub fn is_coordinator(&self) -> bool {
        self.mode() == NodeMode::Coordinator
    }

    /// Subscribe to live role changes. Callers `select!` on `.changed()`.
    pub fn subscribe(&self) -> watch::Receiver<NodeMode> {
        self.inner.tx.subscribe()
    }

    /// Apply a role change and wake every watcher. Persistence is separate.
    pub fn set_runtime(&self, mode: NodeMode) {
        if self.mode() == mode {
            return;
        }
        *self.inner.mode.write().unwrap() = mode;
        let _ = self.inner.tx.send(mode);
    }

    pub fn persisted(&self) -> bool {
        self.inner.persisted.load(Ordering::Relaxed)
    }

    pub fn config_path(&self) -> Option<PathBuf> {
        self.inner.config_path.read().unwrap().clone()
    }

    pub fn set_config_path(&self, path: Option<PathBuf>) {
        *self.inner.config_path.write().unwrap() = path;
    }

    /// Write the mode into the active TOML file, preserving every other key.
    ///
    /// Without a known config path the mode is runtime-only and this succeeds;
    /// `persisted()` reports the distinction.
    pub fn persist(&self, mode: NodeMode) -> Result<()> {
        let Some(path) = self.config_path() else {
            return Ok(());
        };
        crate::config::persist_node_mode(&path, mode)
            .with_context(|| format!("persisting node mode to {}", path.display()))?;
        self.inner.persisted.store(true, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_config(text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lm-swarm-role-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lm-swarm.toml");
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn mode_parses_and_round_trips() {
        assert_eq!(NodeMode::parse("coordinator"), Some(NodeMode::Coordinator));
        assert_eq!(NodeMode::parse(" WORKER "), Some(NodeMode::Worker));
        assert_eq!(NodeMode::parse("hub"), None);
        assert_eq!(NodeMode::default(), NodeMode::Coordinator);
        assert_eq!("worker".parse::<NodeMode>().unwrap(), NodeMode::Worker);
    }

    #[test]
    fn role_switches_and_wakes_watchers() {
        let role = NodeRoleHandle::new(NodeMode::Coordinator, None);
        let mut rx = role.subscribe();
        assert!(role.is_coordinator());
        role.set_runtime(NodeMode::Worker);
        assert!(rx.has_changed().unwrap());
        assert_eq!(*rx.borrow_and_update(), NodeMode::Worker);
        let clone = role.clone();
        clone.set_runtime(NodeMode::Coordinator);
        assert!(role.is_coordinator(), "clones share one state");
    }

    #[test]
    fn conflicting_coordinator_and_demotion_guards() {
        let peers = vec![RolePeer {
            node_id: "a".repeat(64),
            name: "peer-a".into(),
            hostname: "host-a".into(),
            tailscale_ip: Some("100.64.0.2".into()),
        }];
        assert_eq!(conflicting_coordinator(&peers).unwrap().name, "peer-a");
        assert!(conflicting_coordinator(&[]).is_none());
        assert!(demotion_blocked(1, 0));
        assert!(demotion_blocked(0, 2));
        assert!(!demotion_blocked(0, 0));
    }

    #[test]
    fn persistence_preserves_other_settings_and_reloads() {
        let mut base = crate::config::Config::default();
        base.node.mode = "coordinator".into();
        base.node.name = "role-test".into();
        base.discovery.enabled = false;
        base.auth.gateway_api_key = Some("gateway-test-key".into());
        base.auth.admin_api_key = Some("admin-test-key".into());
        let text = toml::to_string_pretty(&base).unwrap();
        let path = temp_config(&text);
        let before = crate::config::Config::load(&path).unwrap();
        assert_eq!(before.node.mode, "coordinator");
        let role = NodeRoleHandle::new(NodeMode::Coordinator, Some(path.clone()));
        role.persist(NodeMode::Worker).unwrap();
        let after = crate::config::Config::load(&path).unwrap();
        assert_eq!(after.node.mode, "worker");
        assert_eq!(after.node.inference_port, before.node.inference_port);
        assert_eq!(after.node.name, before.node.name);
        assert_eq!(
            after.gateway.request_timeout_secs,
            before.gateway.request_timeout_secs
        );
        assert!(role.persisted());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn old_status_payload_defaults_to_worker() {
        let status: crate::control::swarm_broker::NodeStatus =
            serde_json::from_value(serde_json::json!({
                "node_id": "a".repeat(64),
                "models_loaded": [],
                "vram_total_bytes": 0,
                "vram_available_bytes": 0
            }))
            .unwrap();
        assert!(!status.is_coordinator);
    }
}
