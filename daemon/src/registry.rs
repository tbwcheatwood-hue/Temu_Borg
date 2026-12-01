//! Centralized model registry across the swarm.
//!
//! Tracks model metadata, per-node availability, loaded state, roles, and
//! historical performance. Honest about what is known vs. unknown.

use crate::identity::NodeId;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// Capabilities reported for a model. Unknown fields are explicitly `None`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub embedding: Option<bool>,
    pub tool_calling: Option<bool>,
    pub vision: Option<bool>,
}

/// Quantization format (unknown when LM Studio does not report it).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Quantization {
    Q4_0,
    Q4_K_M,
    Q5_K_M,
    Q6_K,
    Q8_0,
    F16,
    F32,
    Other(String),
    Unknown,
}

impl std::fmt::Display for Quantization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Quantization::Q4_0 => write!(f, "Q4_0"),
            Quantization::Q4_K_M => write!(f, "Q4_K_M"),
            Quantization::Q5_K_M => write!(f, "Q5_K_M"),
            Quantization::Q6_K => write!(f, "Q6_K"),
            Quantization::Q8_0 => write!(f, "Q8_0"),
            Quantization::F16 => write!(f, "F16"),
            Quantization::F32 => write!(f, "F32"),
            Quantization::Other(s) => write!(f, "{s}"),
            Quantization::Unknown => write!(f, "unknown"),
        }
    }
}

/// Loaded state of a model on a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoadState {
    Unloaded,
    Loading,
    Loaded,
    LoadFailed,
    Unloading,
}

impl Default for LoadState {
    fn default() -> Self {
        LoadState::Unloaded
    }
}

/// Full model registry entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,                       // model identifier (LM Studio handle)
    pub display_name: String,
    pub family: Option<String>,
    pub architecture: Option<String>,
    pub parameter_count: Option<String>,  // e.g. "8B", "70B"
    pub quantization: Quantization,
    pub context_window: Option<u32>,
    pub format: Option<String>,           // GGUF, MLX, etc.
    pub capabilities: ModelCapabilities,
    pub roles: Vec<String>,               // operational role tags, e.g. swarm/coder
    pub load_state: LoadState,
    pub host_node: Option<NodeId>,
    pub gpu_allocation: Option<String>,   // e.g. "max", "0", "1"
    pub memory_requirement_bytes: Option<u64>,
    pub concurrent_capability: Option<bool>,
    pub backend_compatible: bool,
    pub historical_tokens_per_sec: Option<f64>,
    pub updated_at: i64,
}

impl ModelEntry {
    pub fn new(id: String, display_name: String) -> Self {
        Self {
            id,
            display_name,
            family: None,
            architecture: None,
            parameter_count: None,
            quantization: Quantization::Unknown,
            context_window: None,
            format: None,
            capabilities: ModelCapabilities::default(),
            roles: Vec::new(),
            load_state: LoadState::Unloaded,
            host_node: None,
            gpu_allocation: None,
            memory_requirement_bytes: None,
            concurrent_capability: None,
            backend_compatible: true,
            historical_tokens_per_sec: None,
            updated_at: chrono::Utc::now().timestamp(),
        }
    }
}

/// Role-based model selection criteria (manual override support).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleSelection {
    pub role: String,
    pub capability_hint: Option<String>,
    pub priority: i32,
    pub preferred_models: Vec<String>,
    pub excluded_models: Vec<String>,
}

/// Central registry state. Access is guarded by a lock; all lookups are reads.
#[derive(Debug, Default, Clone)]
pub struct ModelRegistry {
    /// model id -> entry (global view, merged across nodes)
    models: HashMap<String, ModelEntry>,
    /// node id -> set of model ids present on that node
    node_models: HashMap<NodeId, Vec<String>>,
    /// role -> list of model ids tagged with that role
    role_models: HashMap<String, Vec<String>>,
    /// role -> selection policy overrides
    role_selection: HashMap<String, RoleSelection>,
}

impl ModelRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert(&mut self, entry: ModelEntry) {
        let id = entry.id.clone();
        let node = entry.host_node;
        let roles = entry.roles.clone();
        self.models.insert(id.clone(), entry);
        if let Some(node) = node {
            self.node_models
                .entry(node)
                .or_default()
                .push(id.clone());
        }
        for role in &roles {
            self.role_models
                .entry(role.clone())
                .or_default()
                .push(id.clone());
        }
    }

    pub fn get(&self, id: &str) -> Option<&ModelEntry> {
        self.models.get(id)
    }

    pub fn models_on_node(&self, node_id: &NodeId) -> Vec<&ModelEntry> {
        let mut out = Vec::new();
            for id in self.node_models.get(node_id).cloned().unwrap_or_default() {
            if let Some(e) = self.models.get(&id) {
                out.push(e);
            }
        }
        out
    }

    pub fn all(&self) -> Vec<&ModelEntry> {
        self.models.values().collect()
    }

    pub fn loaded_models(&self) -> Vec<&ModelEntry> {
        self.models
            .values()
            .filter(|m| m.load_state == LoadState::Loaded)
            .collect()
    }

    pub fn models_for_role(&self, role: &str) -> Vec<&ModelEntry> {
        let mut out = Vec::new();
        for id in self.role_models.get(role).cloned().unwrap_or_default() {
            if let Some(e) = self.models.get(&id) {
                out.push(e);
            }
        }
        out
    }

    pub fn set_role_selection(&mut self, role: String, sel: RoleSelection) {
        self.role_selection.insert(role, sel);
    }

    pub fn role_selection(&self, role: &str) -> Option<&RoleSelection> {
        self.role_selection.get(role)
    }

    /// Candidate models for a role alias, ordered by priority hint.
    pub fn candidates_for_role(&self, role: &str) -> Vec<&ModelEntry> {
        let mut entries: Vec<&ModelEntry> = self.models_for_role(role);
        if let Some(sel) = self.role_selection(role) {
            let preferred: BTreeMap<i32, &str> = sel
                .preferred_models
                .iter()
                .enumerate()
                .map(|(i, m)| (-(i as i32), m.as_str()))
                .collect();
            entries.sort_by_cached_key(|e| {
                preferred
                    .get(&0)
                    .map(|_| 0)
                    .unwrap_or(1) // placeholder; real sort below
            });
            // Stable sort: preferred models first, then excluded last.
            entries.sort_by(|a, b| {
                let pa = sel.preferred_models.iter().position(|m| m == &a.id);
                let pb = sel.preferred_models.iter().position(|m| m == &b.id);
                let ea = sel.excluded_models.iter().position(|m| m == &a.id);
                let eb = sel.excluded_models.iter().position(|m| m == &b.id);
                match (pa, pb, ea, eb) {
                    (Some(a), Some(b), _, _) => a.cmp(&b),
                    (Some(_), None, _, _) => std::cmp::Ordering::Less,
                    (None, Some(_), _, _) => std::cmp::Ordering::Greater,
                    (_, _, Some(_), None) => std::cmp::Ordering::Greater,
                    (_, _, None, Some(_)) => std::cmp::Ordering::Less,
                    _ => std::cmp::Ordering::Equal,
                }
            });
            // Remove excluded models entirely.
            entries.retain(|e| !sel.excluded_models.iter().any(|m| m == &e.id));
        }
        entries
    }

    pub fn estimate_memory_for_node(&self, _node_id: &NodeId, model_id: &str) -> Option<u64> {
        self.models.get(model_id).and_then(|m| m.memory_requirement_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::NodeId;

    #[test]
    fn upsert_and_lookup() {
        let mut reg = ModelRegistry::new();
        let id = NodeId::from_bytes([9u8; 32]);
        let mut m = ModelEntry::new("llama-3.1-8b".into(), "Llama 3.1 8B".into());
        m.host_node = Some(id);
        m.load_state = LoadState::Loaded;
        m.roles = vec!["swarm/coder".into()];
        reg.upsert(m.clone());
        assert_eq!(reg.get("llama-3.1-8b").unwrap().id, "llama-3.1-8b");
        assert!(reg.models_on_node(&id).iter().any(|m| m.id == "llama-3.1-8b"));
        assert!(reg
            .models_for_role("swarm/coder")
            .iter()
            .any(|m| m.id == "llama-3.1-8b"));
    }

    #[test]
    fn role_candidates_preferred_first() {
        let mut reg = ModelRegistry::new();
        for (i, mid) in ["c", "a", "b"].iter().enumerate() {
            let mut m = ModelEntry::new(mid.to_string(), mid.to_string());
            m.roles = vec!["swarm/draft".into()];
            reg.upsert(m);
        }
        reg.set_role_selection(
            "swarm/draft".into(),
            RoleSelection {
                role: "swarm/draft".into(),
                capability_hint: None,
                priority: 0,
                preferred_models: vec!["a".into()],
                excluded_models: vec!["c".into()],
            },
        );
        let cands = reg.candidates_for_role("swarm/draft");
        let ids: Vec<&str> = cands.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b"]);
        assert!(!ids.contains(&"c"));
    }
}
