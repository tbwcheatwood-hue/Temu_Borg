//! Provider-independent tool call. Every backend is converted into this
//! shape before a tool runs, and converted back when the result is returned
//! to that backend.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Parsed arguments. `Null` when `parse_error` is set.
    pub arguments: Value,
    pub arguments_raw: String,
    pub parse_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub id: String,
    pub name: String,
    pub ok: bool,
    pub output: String,
}

impl ToolCall {
    pub fn new(id: impl Into<String>, name: impl Into<String>, arguments: Value) -> Self {
        let arguments_raw = serde_json::to_string(&arguments).unwrap_or_else(|_| "{}".into());
        Self {
            id: id.into(),
            name: name.into(),
            arguments,
            arguments_raw,
            parse_error: None,
        }
    }
}
