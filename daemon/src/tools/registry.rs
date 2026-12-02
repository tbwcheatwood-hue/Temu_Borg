use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::RwLock;

/// How much supervision a tool needs before an unattended agent may run it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ToolSafety {
    ReadOnly,
    LowRisk,
    #[default]
    ModerateRisk,
    HighRisk,
    Destructive,
}

impl ToolSafety {
    /// Operator and unattended calls may run read-only and low-risk tools.
    /// The interactive agent loop may run the rest, subject to the sandbox.
    pub fn admits_unattended(self) -> bool {
        matches!(self, Self::ReadOnly | Self::LowRisk)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tool {
    pub id: String,
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub timeout_secs: u64,
    pub permissions: Vec<String>,
    pub available: bool,
    /// Omitted by older clients. Those tools stay moderate-risk.
    #[serde(default)]
    pub safety: ToolSafety,
    /// `local` or a node id. Remote execution still uses the existing MCP client.
    #[serde(default = "default_location")]
    pub location: String,
}

fn default_location() -> String {
    "local".into()
}

pub struct ToolRegistry {
    tools: RwLock<HashMap<String, Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self { tools: RwLock::new(HashMap::new()) }
    }

    pub fn register(&self, tool: Tool) -> Result<(), String> {
        let mut g = self.tools.write().map_err(|e| e.to_string())?;
        if g.contains_key(&tool.id) {
            return Err("tool already registered".into());
        }
        g.insert(tool.id.clone(), tool);
        Ok(())
    }

    pub fn remove(&self, id: &str) -> bool {
        self.tools.write().map(|mut g| g.remove(id).is_some()).unwrap_or(false)
    }

    pub fn get(&self, id: &str) -> Option<Tool> {
        self.tools.read().ok()?.get(id).cloned()
    }

    pub fn by_name(&self, name: &str) -> Option<Tool> {
        self.tools.read().ok()?.values().find(|tool| tool.name == name).cloned()
    }

    pub fn list(&self) -> Vec<Tool> {
        self.tools.read().map(|g| g.values().cloned().collect()).unwrap_or_default()
    }
}

impl Default for ToolRegistry {
    fn default() -> Self { Self::new() }
}
