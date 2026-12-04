//! Instructions for models that have no native tool API.
//!
//! The model must answer with one JSON object. After each call it receives
//! a user message beginning with `[TOOL RESULT]`. `finish` ends the loop.

use serde_json::Value;

pub fn assisted_instructions(tools: &[Value]) -> String {
    let mut text = String::from(
        "TOOL PROTOCOL:\n\
         When you need to inspect or modify the workspace or run commands, call a tool by replying with exactly one JSON object and no other text.\n\
         Shape: {\"tool\":\"<name>\",\"arguments\":{...}}\n\
         If no tool is needed, reply normally in plain text. After calling tools and finishing the task, reply with {\"tool\":\"finish\",\"arguments\":{\"summary\":\"what you changed and how you checked it\"}} (or a concise plain-text summary).\n\
         If you cannot finish, use finish anyway and say why in the summary.\n\
         Do not wrap the JSON in markdown.\n\
         A message that starts with [TOOL RESULT] is the real output of a tool that already ran. Use that output. Do not claim a tool ran unless that message is in the conversation. Do not write the words [TOOL RESULT] into a file.\n\
         Install Python packages in a virtualenv inside the workspace (`.venv`) and run programs with `.venv/bin/python`. System pip may refuse a system-wide install.\n\n\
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
     Use the tool API rather than describing a call in prose. A tool result in the conversation is the real output of a call that already ran; do not invent a result or repeat the same call. \
     Install Python packages in a virtualenv inside the workspace (`.venv`) and run programs with `.venv/bin/python`. System pip may refuse a system-wide install. \
     When the task is done, stop calling tools and summarize only what a tool result showed."
}

pub fn tool_result_message(name: &str, output: &str, ok: bool) -> Value {
    let flag = if ok { "" } else { "(ERROR) " };
    serde_json::json!({
        "role": "user",
        "content": format!("[TOOL RESULT] {flag}{name}\n{output}\nContinue with one JSON tool call, or finish.")
    })
}

pub const NUDGE: &str = "That reply was not a valid JSON tool call. Reply with exactly one JSON object matching {\"tool\":\"<name>\",\"arguments\":{...}}, or {\"tool\":\"finish\",\"arguments\":{\"summary\":\"...\"}}. No other text.";
