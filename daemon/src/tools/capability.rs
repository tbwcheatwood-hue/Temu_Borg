//! What a model can do with tools, discovered by a live probe or set by hand.
//!
//! Config overrides win over a saved probe. A probe is one real completion
//! that asks the model to call `capability_probe`. Structured tool calls mean
//! native support. A text-only reply means the assisted protocol is required.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Native,
    Assisted,
}

impl Protocol {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "native" => Some(Self::Native),
            "assisted" | "text" => Some(Self::Assisted),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Assisted => "assisted",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    protocol: Protocol,
    source: String,
}

#[derive(Debug)]
pub struct CapabilityBook {
    path: PathBuf,
    entries: RwLock<HashMap<String, Entry>>,
    overrides: HashMap<String, Protocol>,
}

impl CapabilityBook {
    pub fn load(path: &Path, overrides: HashMap<String, Protocol>) -> Self {
        let entries = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self { path: path.to_path_buf(), entries: RwLock::new(entries), overrides }
    }

    /// Config override, then a saved manual override, then a saved probe.
    pub fn resolve(&self, model: &str) -> Option<Protocol> {
        if let Some(protocol) = self.overrides.get(model) {
            return Some(*protocol);
        }
        self.entries.read().ok()?.get(model).map(|e| e.protocol)
    }

    pub fn remember(&self, model: &str, protocol: Protocol, source: &str) {
        if self.overrides.contains_key(model) {
            return;
        }
        if let Ok(mut entries) = self.entries.write() {
            entries.insert(model.to_string(), Entry { protocol, source: source.into() });
            self.persist(&entries);
        }
    }

    pub fn set_manual(&self, model: &str, protocol: Option<Protocol>) {
        if let Ok(mut entries) = self.entries.write() {
            match protocol {
                Some(protocol) => {
                    entries.insert(model.to_string(), Entry { protocol, source: "override".into() });
                }
                None => {
                    entries.remove(model);
                }
            }
            self.persist(&entries);
        }
    }

    pub fn list(&self) -> Vec<Value> {
        let mut rows = Vec::new();
        if let Ok(entries) = self.entries.read() {
            for (model, entry) in entries.iter() {
                let protocol = self.overrides.get(model).copied().unwrap_or(entry.protocol);
                let source = if self.overrides.contains_key(model) { "config" } else { entry.source.as_str() };
                rows.push(serde_json::json!({
                    "model": model,
                    "protocol": protocol.as_str(),
                    "source": source,
                }));
            }
        }
        for (model, protocol) in &self.overrides {
            if rows.iter().any(|row| row.get("model").and_then(|v| v.as_str()) == Some(model)) {
                continue;
            }
            rows.push(serde_json::json!({"model": model, "protocol": protocol.as_str(), "source": "config"}));
        }
        rows
    }

    fn persist(&self, entries: &HashMap<String, Entry>) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(entries) {
            let _ = std::fs::write(&self.path, text);
        }
    }
}

/// Tool definition used only by the capability probe. It is not executable.
pub fn probe_tool() -> Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": "capability_probe",
            "description": "Report that native tool calling works.",
            "parameters": {
                "type": "object",
                "properties": {"token": {"type": "string"}},
                "required": ["token"]
            }
        }
    })
}

pub fn probe_messages() -> Vec<Value> {
    vec![serde_json::json!({
        "role": "user",
        "content": "Call the capability_probe tool with token set to ready. Do not answer in prose."
    })]
}
