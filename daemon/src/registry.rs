//! Centralized model registry across the swarm.
//!
//! Tracks model metadata, per-node availability, loaded state, roles, and
//! historical performance. Honest about what is known vs. unknown.

use crate::identity::NodeId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Capabilities reported for a model. Unknown fields are explicitly `None`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub embedding: Option<bool>,
    pub tool_calling: Option<bool>,
    pub vision: Option<bool>,
}

/// Quantization format (unknown when LM Studio does not report it).
#[allow(non_camel_case_types)]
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
#[derive(Default)]
pub enum LoadState {
    #[default]
    Unloaded,
    Loading,
    Loaded,
    LoadFailed,
    Unloading,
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
    /// The node this entry's load state describes. For a model several nodes
    /// hold, it is the first node that reported it.
    pub host_node: Option<NodeId>,
    /// Every node whose inventory lists this model. Empty for entries written
    /// before this field existed, which then rely on `host_node` alone.
    #[serde(default)]
    pub host_nodes: Vec<NodeId>,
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
            host_nodes: Vec::new(),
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
    /// node id -> set of model ids currently loaded in VRAM on that node
    loaded_on_node: HashMap<NodeId, HashSet<String>>,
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
        let entry_load_state = entry.load_state;
        // A second node reporting the same model id adds to the inventory. It
        // must not take over the first node's load state, which describes where
        // the model is resident right now. A refresh writes a fresh entry with
        // no roles, so an operator assignment already on the model is kept.
        let existing = self.models.get(&id);
        let load_state = existing.map_or(entry.load_state, |old| old.load_state);
        let host_node = existing.and_then(|old| old.host_node).or(node);
        let mut host_nodes = existing.map(|old| old.host_nodes.clone()).unwrap_or_default();
        if let Some(node) = node
            && !host_nodes.contains(&node)
        {
            host_nodes.push(node);
        }
        let mut roles = existing.map(|old| old.roles.clone()).unwrap_or_default();
        for role in &entry.roles {
            if !roles.iter().any(|kept| kept == role) {
                roles.push(role.clone());
            }
        }
        let mut entry = entry;
        entry.load_state = load_state;
        entry.host_node = host_node;
        entry.host_nodes = host_nodes;
        entry.roles = roles;
        self.models.insert(id.clone(), entry);
        if let Some(n) = node
            && entry_load_state == LoadState::Loaded
        {
            self.loaded_on_node.entry(n).or_default().insert(id.clone());
        }
        let roles = self.models[&id].roles.clone();
        let nodes = self.models[&id].host_nodes.clone();
        for node in nodes {
            // Called once per tick: append only when missing so lists cannot grow forever.
            let list = self.node_models.entry(node).or_default();
            if !list.contains(&id) {
                list.push(id.clone());
            }
        }
        for role in &roles {
            let list = self.role_models.entry(role.clone()).or_default();
            if !list.contains(&id) {
                list.push(id.clone());
            }
        }
    }

    /// Remove a model and its node index entry.
    pub fn remove(&mut self, id: &str) {
        if let Some(old) = self.models.remove(id) {
            for node in old.host_nodes.iter().copied().chain(old.host_node) {
                if let Some(list) = self.node_models.get_mut(&node) {
                    list.retain(|m| m != id);
                }
                if let Some(loaded) = self.loaded_on_node.get_mut(&node) {
                    loaded.remove(id);
                }
            }
        }
    }

    /// Set a node's inventory to exactly `entries`: models that node no longer
    /// has are removed, so a refresh can never grow the registry. A model
    /// another node still holds stays.
    pub fn replace_node_models(&mut self, node: NodeId, entries: Vec<ModelEntry>) {
        let keep: std::collections::HashSet<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        let stale: Vec<String> = self
            .models_on_node(&node)
            .into_iter()
            .filter(|e| !keep.contains(e.id.as_str()))
            .map(|e| e.id.clone())
            .collect();
        for id in stale {
            // Drop this node from the inventory. The model itself only goes
            // when no node holds it any more.
            if let Some(entry) = self.models.get_mut(&id) {
                entry.host_nodes.retain(|n| *n != node);
                if entry.host_node == Some(node) {
                    entry.host_node = entry.host_nodes.first().copied();
                }
            }
            if let Some(list) = self.node_models.get_mut(&node) {
                list.retain(|m| m != &id);
            }
            if let Some(loaded) = self.loaded_on_node.get_mut(&node) {
                loaded.remove(&id);
            }
            let still_held = self.models.get(&id).is_some_and(|e| !e.host_nodes.is_empty());
            if !still_held {
                self.remove(&id);
            }
        }
        for entry in entries {
            self.upsert(entry);
        }
    }

    pub fn get(&self, id: &str) -> Option<&ModelEntry> {
        self.models.get(id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut ModelEntry> {
        self.models.get_mut(id)
    }

    /// Record where a model is resident. Only the node that owns the LM Studio
    /// instance reports this, so a peer's inventory refresh never changes it.
    pub fn set_load_state(&mut self, id: &str, node: NodeId, state: LoadState) {
        if state == LoadState::Loaded {
            self.loaded_on_node.entry(node).or_default().insert(id.to_string());
        } else if let Some(loaded) = self.loaded_on_node.get_mut(&node) {
            loaded.remove(id);
        }
        if let Some(entry) = self.models.get_mut(id) {
            entry.load_state = state;
            entry.host_node = Some(node);
            if !entry.host_nodes.contains(&node) {
                entry.host_nodes.push(node);
            }
        }
    }

    /// True if `id` is currently loaded in VRAM on `node`.
    pub fn is_loaded_on(&self, id: &str, node: &NodeId) -> bool {
        if self.loaded_on_node.get(node).is_some_and(|set| set.contains(id)) {
            return true;
        }
        self.models
            .get(id)
            .is_some_and(|m| m.host_node == Some(*node) && m.load_state == LoadState::Loaded)
    }

    /// Identifiers of all models currently loaded in VRAM on `node`.
    pub fn loaded_models_on(&self, node: &NodeId) -> Vec<String> {
        let mut out: Vec<String> = self
            .loaded_on_node
            .get(node)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();
        for m in self.models_on_node(node) {
            if m.host_node == Some(*node) && m.load_state == LoadState::Loaded && !out.contains(&m.id) {
                out.push(m.id.clone());
            }
        }
        out.sort();
        out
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
            entries.sort_by_cached_key(|_e| {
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

    /// Tag `model` with `role` so `swarm/<role>` resolves to it.
    pub fn assign_role(&mut self, role: &str, model: &str) -> Result<(), String> {
        if !self.models.contains_key(model) {
            return Err(format!("unknown model {model}"));
        }
        if let Some(entry) = self.models.get_mut(model)
            && !entry.roles.iter().any(|r| r == role) {
                entry.roles.push(role.to_string());
            }
        let list = self.role_models.entry(role.to_string()).or_default();
        if !list.contains(&model.to_string()) {
            list.push(model.to_string());
        }
        self.role_selection.insert(
            role.to_string(),
            RoleSelection {
                role: role.to_string(),
                capability_hint: None,
                priority: 0,
                preferred_models: vec![model.to_string()],
                excluded_models: Vec::new(),
            },
        );
        Ok(())
    }

    pub fn clear_role(&mut self, role: &str) {
        self.role_selection.remove(role);
        if let Some(ids) = self.role_models.remove(role) {
            for id in ids {
                if let Some(entry) = self.models.get_mut(&id) {
                    entry.roles.retain(|r| r != role);
                }
            }
        }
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
    fn repeated_upserts_do_not_grow_index() {
        let mut reg = ModelRegistry::new();
        let id = NodeId::from_bytes([3u8; 32]);
        for _ in 0..1000 {
            let mut m = ModelEntry::new("m".into(), "m".into());
            m.host_node = Some(id);
            m.roles = vec!["swarm/coder".into()];
            reg.upsert(m);
        }
        assert_eq!(reg.models_on_node(&id).len(), 1);
        assert_eq!(reg.models_for_role("swarm/coder").len(), 1);
        reg.remove("m");
        assert!(reg.get("m").is_none());
        assert!(reg.models_on_node(&id).is_empty());
    }

    #[test]
    fn role_candidates_preferred_first() {
        let mut reg = ModelRegistry::new();
        for mid in ["c", "a", "b"] {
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

    #[test]
    fn assign_role_resolves_swarm_alias_and_rejects_unknown_models() {
        let mut reg = ModelRegistry::new();
        reg.upsert(ModelEntry::new("llama".into(), "Llama".into()));
        assert!(reg.assign_role("coder", "missing").is_err());
        reg.assign_role("coder", "llama").unwrap();
        assert_eq!(reg.candidates_for_role("coder")[0].id, "llama");
        reg.clear_role("coder");
        assert!(reg.candidates_for_role("coder").is_empty());
    }

    #[test]
    fn two_nodes_can_hold_the_same_model_and_the_first_keeps_its_load_state() {
        let mut reg = ModelRegistry::new();
        let a = NodeId::from_bytes([1u8; 32]);
        let b = NodeId::from_bytes([2u8; 32]);
        let mut on_a = ModelEntry::new("llama".into(), "Llama".into());
        on_a.host_node = Some(a);
        on_a.load_state = LoadState::Loaded;
        reg.upsert(on_a);
        // A peer's beacon lists the same id while it is loaded here.
        let mut on_b = ModelEntry::new("llama".into(), "Llama".into());
        on_b.host_node = Some(b);
        reg.upsert(on_b);
        assert_eq!(reg.get("llama").unwrap().host_node, Some(a), "the resident node is still reported");
        assert_eq!(reg.get("llama").unwrap().load_state, LoadState::Loaded);
        assert!(reg.models_on_node(&a).iter().any(|m| m.id == "llama"), "node a still has it");
        assert!(reg.models_on_node(&b).iter().any(|m| m.id == "llama"), "node b has it too");
        // The local refresh replaces node a's inventory and must not drop b.
        let mut again = ModelEntry::new("llama".into(), "Llama".into());
        again.host_node = Some(a);
        reg.replace_node_models(a, vec![again]);
        assert!(reg.models_on_node(&b).iter().any(|m| m.id == "llama"));
        reg.set_load_state("llama", a, LoadState::Unloaded);
        assert_eq!(reg.get("llama").unwrap().load_state, LoadState::Unloaded);
        // When b stops listing it, only b's index entry goes.
        reg.replace_node_models(b, vec![]);
        assert!(reg.models_on_node(&b).is_empty());
        assert!(reg.get("llama").is_some());
        assert!(reg.models_on_node(&a).iter().any(|m| m.id == "llama"));
        // When the last node drops it, the model goes.
        reg.replace_node_models(a, vec![]);
        assert!(reg.get("llama").is_none());
    }

    #[test]
    fn a_model_refresh_keeps_an_assigned_role() {
        let mut reg = ModelRegistry::new();
        let node = NodeId::from_bytes([3u8; 32]);
        let mut entry = ModelEntry::new("llama".into(), "Llama".into());
        entry.host_node = Some(node);
        reg.upsert(entry);
        reg.assign_role("coder", "llama").unwrap();
        let mut again = ModelEntry::new("llama".into(), "Llama".into());
        again.host_node = Some(node);
        reg.replace_node_models(node, vec![again]);
        assert_eq!(reg.candidates_for_role("coder")[0].id, "llama");
        assert!(reg.get("llama").unwrap().roles.iter().any(|role| role == "coder"));
    }
}
