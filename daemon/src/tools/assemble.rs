//! Assemble a tool call from streamed fragments.
//!
//! OpenAI-compatible servers send `tool_calls` across many SSE deltas.
//! Fragments that share an index belong to one call. The name and id usually
//! arrive once; argument text arrives in pieces and is concatenated.

use super::extract::parse_relaxed;
use super::format::ToolCall;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default)]
struct Slot {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Clone, Debug, Default)]
pub struct Assembler {
    slots: BTreeMap<usize, Slot>,
}

impl Assembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// `replace_arguments` is for servers that send the whole argument object
    /// on each chunk (Ollama) rather than a growing string.
    pub fn push(
        &mut self,
        index: usize,
        id: Option<&str>,
        name: Option<&str>,
        arguments: Option<&str>,
        replace_arguments: bool,
    ) {
        let slot = self.slots.entry(index).or_default();
        if let Some(id) = id {
            if !id.is_empty() {
                slot.id = id.to_string();
            }
        }
        if let Some(name) = name {
            if !name.is_empty() {
                // A later fragment may repeat the full name or extend it.
                if slot.name.is_empty() || name.starts_with(&slot.name) {
                    slot.name = name.to_string();
                } else if !slot.name.ends_with(name) {
                    slot.name.push_str(name);
                }
            }
        }
        if let Some(arguments) = arguments {
            if replace_arguments {
                slot.arguments = arguments.to_string();
            } else {
                slot.arguments.push_str(arguments);
            }
        }
    }

    pub fn finish(&self, id_prefix: &str) -> Vec<ToolCall> {
        self.slots
            .iter()
            .filter(|(_, slot)| !slot.name.is_empty() || !slot.arguments.is_empty())
            .enumerate()
            .map(|(n, (_, slot))| materialize(slot, n, id_prefix))
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }
}

fn materialize(slot: &Slot, n: usize, id_prefix: &str) -> ToolCall {
    let id = if slot.id.is_empty() {
        format!("{id_prefix}_{n}")
    } else {
        slot.id.clone()
    };
    let raw = slot.arguments.clone();
    if slot.name.is_empty() {
        return ToolCall {
            id,
            name: String::new(),
            arguments: serde_json::Value::Null,
            arguments_raw: raw,
            parse_error: Some("tool call is missing a name".into()),
        };
    }
    if raw.trim().is_empty() {
        return ToolCall::new(id, slot.name.clone(), serde_json::json!({}));
    }
    match parse_relaxed(&raw) {
        Some(serde_json::Value::Object(map)) => ToolCall::new(id, slot.name.clone(), serde_json::Value::Object(map)),
        Some(_) => ToolCall {
            id,
            name: slot.name.clone(),
            arguments: serde_json::Value::Null,
            arguments_raw: raw,
            parse_error: Some("tool arguments must be a JSON object".into()),
        },
        None => ToolCall {
            id,
            name: slot.name.clone(),
            arguments: serde_json::Value::Null,
            arguments_raw: raw,
            parse_error: Some("tool arguments were not valid JSON".into()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_split_arguments_and_keeps_indexes() {
        let mut asm = Assembler::new();
        let raw = r#"{"path":"main.py","content":"print(1)"}"#;
        asm.push(0, Some("call_a"), Some("write_file"), None, false);
        for chunk in raw.as_bytes().chunks(7) {
            asm.push(0, None, None, Some(std::str::from_utf8(chunk).unwrap()), false);
        }
        asm.push(1, Some("call_b"), Some("list_dir"), Some(r#"{"path":"."}"#), false);
        let calls = asm.finish("call");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_a");
        assert_eq!(calls[0].name, "write_file");
        assert_eq!(calls[0].arguments["content"], "print(1)");
        assert!(calls[0].parse_error.is_none());
        assert_eq!(calls[1].name, "list_dir");
    }
}
