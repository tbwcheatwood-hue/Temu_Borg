//! Instructions for models that have no native tool API.
//!
//! The model must answer with one JSON object. After each call it receives
//! a user message beginning with `[TOOL RESULT]`. `finish` ends the loop.

use serde_json::Value;

pub fn assisted_instructions(tools: &[Value]) -> String {
    let mut text = String::from(
        "TOOL PROTOCOL:\n\
         You can use the workspace only by calling tools. Reply with exactly one JSON object and no other text.\n\
         Shape: {\"tool\":\"<name>\",\"arguments\":{...}}\n\
         When the task is finished, reply with {\"tool\":\"finish\",\"arguments\":{\"summary\":\"what you changed and how you checked it\"}}.\n\
         If you cannot finish, use finish anyway and say why in the summary.\n\
         Do not wrap the JSON in markdown.\n\n\
         Available tools:\n",
    );
    for tool in tools {
        text.push_str(&serde_json::to_string(tool).unwrap_or_default());
        text.push('\n');
    }
    text
}

pub fn native_instructions() -> &'static str {
    "You can call the provided tools to inspect files, change files, and run commands in the workspace. \
     Use the tool API rather than describing a call in prose. When the task is done, stop calling tools and summarize what you verified."
}

pub fn tool_result_message(name: &str, output: &str, ok: bool) -> Value {
    let flag = if ok { "" } else { "(ERROR) " };
    serde_json::json!({
        "role": "user",
        "content": format!("[TOOL RESULT] {flag}{name}\n{output}\nContinue with one JSON tool call, or finish.")
    })
}

pub const NUDGE: &str = "That reply was not a JSON tool call. Reply with exactly one JSON object, for example {\"tool\":\"list_dir\",\"arguments\":{\"path\":\".\"}} or {\"tool\":\"finish\",\"arguments\":{\"summary\":\"...\"}}. No other text.";
