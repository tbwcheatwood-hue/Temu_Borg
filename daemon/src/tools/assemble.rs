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
        if let Some(id) = id
            && !id.is_empty()
        {
            slot.id = id.to_string();
        }
        if let Some(name) = name
            && !name.is_empty()
        {
            // A later fragment may repeat the full name or extend it.
            if slot.name.is_empty() || name.starts_with(&slot.name) {
                slot.name = name.to_string();
            } else if !slot.name.ends_with(name) {
                slot.name.push_str(name);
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

/// Keep the system prompt, repo map, and active plan, plus the latest turns.
/// Older read/search/command results collapse to one line so a long app-generation
/// loop stays inside a small KV cache.
pub fn prune_messages(messages: &[serde_json::Value], keep_turns: usize, budget_chars: usize) -> Vec<serde_json::Value> {
    let keep_turns = keep_turns.clamp(4, 6);
    let mut system = Vec::new();
    let mut rest = Vec::new();
    for message in messages {
        if message.get("role").and_then(|role| role.as_str()) == Some("system") || protected(message) {
            system.push(message.clone());
        } else {
            rest.push(message.clone());
        }
    }
    let assistant_at: Vec<usize> = rest
        .iter()
        .enumerate()
        .filter(|(_, message)| message.get("role").and_then(|role| role.as_str()) == Some("assistant"))
        .map(|(index, _)| index)
        .collect();
    let cut = if assistant_at.len() > keep_turns {
        assistant_at[assistant_at.len() - keep_turns]
    } else {
        0
    };
    let mut out = system;
    for (index, message) in rest.into_iter().enumerate() {
        if index >= cut {
            out.push(message);
        } else {
            out.push(compress_message(&message));
        }
    }
    shrink_to_budget(&mut out, budget_chars);
    out
}

fn protected(message: &serde_json::Value) -> bool {
    let content = message.get("content").and_then(|value| value.as_str()).unwrap_or("");
    content.contains("REPO MAP:") || content.contains("TOOL PROTOCOL:") || content.contains("ACTIVE PLAN:")
}

fn compress_message(message: &serde_json::Value) -> serde_json::Value {
    let mut cloned = message.clone();
    let content = cloned.get("content").and_then(|value| value.as_str()).unwrap_or("");
    if let Some(summary) = summarize_tool(content) {
        cloned["content"] = serde_json::Value::String(summary);
    }
    cloned
}

fn summarize_tool(content: &str) -> Option<String> {
    let lower = content.to_ascii_lowercase();
    for name in ["read_file", "search_code", "run_command", "list_files"] {
        let marked = lower.contains("[tool result]") && lower.contains(name);
        let role_dump = lower.starts_with(name);
        if !marked && !role_dump {
            continue;
        }
        let span = content
            .lines()
            .find_map(|line| line.strip_prefix("showing:").map(str::trim))
            .unwrap_or("");
        if span.is_empty() {
            return Some(format!("[{name} — omitted to save context]"));
        }
        return Some(format!("[{name} {span} — omitted to save context]"));
    }
    if content.len() > 800 && lower.contains("[tool result]") {
        return Some("[tool result — omitted to save context]".into());
    }
    None
}

fn shrink_to_budget(messages: &mut [serde_json::Value], budget_chars: usize) {
    if budget_chars == 0 {
        return;
    }
    loop {
        if char_len(messages) <= budget_chars {
            break;
        }
        let Some(index) = messages.iter().position(|message| {
            if protected(message) || message.get("role").and_then(|role| role.as_str()) == Some("system") {
                return false;
            }
            let content = message.get("content").and_then(|value| value.as_str()).unwrap_or("");
            content.len() > 160 && !content.contains("omitted to save context")
        }) else {
            break;
        };
        let content = messages[index].get("content").and_then(|value| value.as_str()).unwrap_or("").to_string();
        let replacement = summarize_tool(&content).unwrap_or_else(|| {
            let clipped: String = content.chars().take(80).collect();
            format!("{clipped} …")
        });
        messages[index]["content"] = serde_json::Value::String(replacement);
    }
}

fn char_len(messages: &[serde_json::Value]) -> usize {
    messages.iter().map(|message| message.to_string().len()).sum()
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

    #[test]
    fn older_tool_results_are_compressed_inside_the_budget() {
        use serde_json::json;
        let old_body = "OLD_PAYLOAD_".repeat(40);
        let mut messages = vec![
            json!({"role":"system","content":"TOOL PROTOCOL:\nstay"}),
            json!({"role":"system","content":"REPO MAP:\nsrc/main.rs: fn main"}),
            json!({"role":"system","content":"ACTIVE PLAN:\nverify cargo check"}),
        ];
        for n in 0..8 {
            messages.push(json!({"role":"assistant","content": format!("step {n}")}));
            let body = if n == 0 { old_body.clone() } else { format!("body {n}") };
            messages.push(json!({
                "role":"user",
                "content": format!("[TOOL RESULT] read_file\ntotal_lines: 400\nshowing: 1-120\n{body}")
            }));
        }
        messages.push(json!({"role":"assistant","content":"latest plan stays"}));
        messages.push(json!({"role":"user","content":"[TOOL RESULT] read_file\nshowing: 10-20\nRECENT_PAYLOAD"}));
        let pruned = prune_messages(&messages, 4, 2500);
        let joined = pruned.iter().map(|message| message.to_string()).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("TOOL PROTOCOL:"), "{joined}");
        assert!(joined.contains("REPO MAP:"), "{joined}");
        assert!(joined.contains("ACTIVE PLAN:"), "{joined}");
        assert!(joined.contains("omitted to save context"), "{joined}");
        assert!(joined.contains("latest plan stays"), "{joined}");
        assert!(joined.contains("RECENT_PAYLOAD"), "{joined}");
        assert!(joined.len() <= 2500, "len {}", joined.len());
        assert!(!joined.contains("OLD_PAYLOAD_"), "old file body leaked");
    }
}
