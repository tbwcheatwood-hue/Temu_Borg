//! Built-in tools the agent can run without a network service.

use super::format::ToolResult;
use super::sandbox::{self, SandboxPolicy};
use crate::tools::qr;
use crate::tools::registry::Tool;
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builtin {
    ListDir,
    ListFiles,
    SearchCode,
    ReadFile,
    WriteFile,
    EditFile,
    DeleteFile,
    RunCommand,
    Qr,
    MemorySync,
}

impl Builtin {
    pub fn name(self) -> &'static str {
        match self {
            Self::ListDir => "list_dir",
            Self::ListFiles => "list_files",
            Self::SearchCode => "search_code",
            Self::ReadFile => "read_file",
            Self::WriteFile => "write_file",
            Self::EditFile => "edit_file",
            Self::DeleteFile => "delete_file",
            Self::RunCommand => "run_command",
            Self::Qr => "qr_generate",
            Self::MemorySync => crate::repo_memory::SYNC_TOOL_NAME,
        }
    }

    pub fn definition(self) -> Tool {
        let (description, parameters, permissions, timeout, safety) = match self {
            Self::ListDir => (
                "List files and directories inside one workspace directory.",
                json!({"type":"object","properties":{"path":{"type":"string","description":"Relative directory. Use . for the workspace root."}},"required":["path"]}),
                vec!["fs.read".into()],
                15,
                crate::tools::registry::ToolSafety::ReadOnly,
            ),
            Self::ListFiles => (
                "List workspace files matching a glob. Honors .gitignore and skips .git, node_modules, and target. Results are capped.",
                json!({"type":"object","properties":{"glob":{"type":"string","description":"Glob such as **/*.rs. Defaults to all files."},"max_results":{"type":"integer","description":"Cap. Defaults to 200."}}}),
                vec!["fs.read".into()],
                20,
                crate::tools::registry::ToolSafety::ReadOnly,
            ),
            Self::SearchCode => (
                "Search workspace text with a regex. Returns file:line: snippet, capped.",
                json!({"type":"object","properties":{"regex":{"type":"string"},"path":{"type":"string","description":"File or directory relative to the workspace. Defaults to the root."},"max_matches":{"type":"integer"}},"required":["regex"]}),
                vec!["fs.read".into()],
                20,
                crate::tools::registry::ToolSafety::ReadOnly,
            ),
            Self::ReadFile => (
                "Read a UTF-8 workspace file as 1-indexed lines. At most 250 lines per call. The header includes total_lines so you can paginate.",
                json!({"type":"object","properties":{"path":{"type":"string"},"start_line":{"type":"integer"},"end_line":{"type":"integer"}},"required":["path"]}),
                vec!["fs.read".into()],
                15,
                crate::tools::registry::ToolSafety::ReadOnly,
            ),
            Self::WriteFile => (
                "Create or replace a workspace file. Parent directories are created. Use edit_file for surgical changes.",
                json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}),
                vec!["fs.write".into()],
                15,
                crate::tools::registry::ToolSafety::HighRisk,
            ),
            Self::EditFile => (
                "Replace one unique snippet. Exact text wins; whitespace-normalized text is the fallback. A missing or ambiguous search_block returns nearby context instead of rewriting the file.",
                json!({"type":"object","properties":{"path":{"type":"string"},"search_block":{"type":"string"},"replace_block":{"type":"string"},"old":{"type":"string"},"new":{"type":"string"}},"required":["path"]}),
                vec!["fs.write".into()],
                15,
                crate::tools::registry::ToolSafety::ModerateRisk,
            ),
            Self::DeleteFile => (
                "Delete one file inside the workspace. Directories are refused.",
                json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
                vec!["fs.write".into()],
                15,
                crate::tools::registry::ToolSafety::HighRisk,
            ),
            Self::RunCommand => (
                "Run a shell command inside the workspace sandbox. Pass cmd, optional cwd, and timeout_secs (default 60, hard cap 600). The result is JSON with exit_code, timed_out, stdout_tail, and stderr_tail (last 100 lines). The legacy command field is still accepted.",
                json!({"type":"object","properties":{"cmd":{"type":"string"},"command":{"type":"string"},"cwd":{"type":"string"},"timeout_secs":{"type":"integer"}}}),
                vec!["process.exec".into()],
                180,
                crate::tools::registry::ToolSafety::Destructive,
            ),
            Self::Qr => (
                "Generate a PNG QR code and return it as base64. This is a direct helper, not a project the agent should build.",
                json!({"type":"object","properties":{"text":{"type":"string"},"size":{"type":"integer"}},"required":["text"]}),
                vec!["qr".into()],
                15,
                crate::tools::registry::ToolSafety::LowRisk,
            ),
            Self::MemorySync => (
                "Flush or pull repo memory for a workspace. Writes `.temu-borg/memory.md` (the full ledger any agent can read and edit) and refreshes the managed digest block in `AGENTS.md`. direction is export (SQLite -> files), import (files -> SQLite) or both; workspace defaults to the daemon's active workspace. Returns the exported/imported/updated/conflict counts. Needs operator approval and refuses while the read-only MCP lockdown is engaged.",
                json!({
                    "type": "object",
                    "properties": {
                        "workspace": {"type": "string", "description": "Absolute workspace root. Defaults to the active workspace."},
                        "direction": {"type": "string", "enum": ["export", "import", "both"], "description": "Defaults to both."},
                        "include_agents_md": {"type": "boolean", "description": "Also rewrite the AGENTS.md digest. Defaults to the workspace setting."}
                    }
                }),
                vec!["memory.write".into()],
                60,
                crate::tools::registry::ToolSafety::ModerateRisk,
            ),
        };
        Tool {
            id: self.name().into(),
            name: self.name().into(),
            description: description.into(),
            parameters,
            timeout_secs: timeout,
            permissions,
            available: true,
            safety,
            location: "local".into(),
        }
    }

    /// Tools offered to an agent that is supposed to build and test software.
    pub fn agent_tools() -> &'static [Builtin] {
        &[
            Self::ListFiles,
            Self::SearchCode,
            Self::ReadFile,
            Self::EditFile,
            Self::WriteFile,
            Self::DeleteFile,
            Self::RunCommand,
            Self::ListDir,
            Self::Qr,
        ]
    }
}

pub async fn run(kind: Builtin, id: &str, args: &Value, policy: &SandboxPolicy) -> ToolResult {
    let name = kind.name();
    if kind.definition().permissions.iter().any(|p| policy.denied.iter().any(|d| d == p)) {
        return fail(id, name, "this tool is disabled by permission policy");
    }
    let result = match kind {
        Builtin::ListDir => arg(args, "path").and_then(|path| sandbox::list_dir(&policy.root, path)),
        Builtin::ListFiles => {
            let glob = opt_str(args, "glob").unwrap_or("**/*");
            let max_results = int_arg(args, "max_results").unwrap_or(0);
            super::workspace::list_files(&policy.root, glob, max_results)
        }
        Builtin::SearchCode => match arg(args, "regex") {
            Ok(regex) => {
                let path = opt_str(args, "path").unwrap_or(".");
                let max_matches = int_arg(args, "max_matches").unwrap_or(0);
                super::workspace::search_code(&policy.root, regex, path, max_matches)
            }
            Err(e) => Err(e),
        },
        Builtin::ReadFile => match arg(args, "path") {
            Ok(path) => {
                let start = int_arg(args, "start_line").unwrap_or(1);
                let end = int_arg(args, "end_line").unwrap_or(start.saturating_add(super::workspace::MAX_READ_LINES - 1));
                super::workspace::read_file_window(&policy.root, path, start, end)
            }
            Err(e) => Err(e),
        },
        Builtin::WriteFile => match (arg(args, "path"), arg(args, "content")) {
            (Ok(path), Ok(content)) => match sandbox::write_file(&policy.root, path, content, policy.max_write) {
                Ok(wrote) => {
                    super::repo_map::note_change(&policy.root, path);
                    Ok(wrote)
                }
                Err(err) => Err(err),
            },
            (Err(e), _) | (_, Err(e)) => Err(e),
        },
        Builtin::EditFile => match arg(args, "path") {
            Ok(path) => match opt_str(args, "search_block").or_else(|| opt_str(args, "old")) {
                Some(search) => match args.get("replace_block").or_else(|| args.get("new")).and_then(|v| v.as_str()) {
                    Some(replace) => match super::workspace::edit_block(&policy.root, path, search, replace, policy.max_write) {
                        Ok(edited) => {
                            super::repo_map::note_change(&policy.root, path);
                            Ok(edited)
                        }
                        Err(err) => Err(err),
                    },
                    None => Err("argument `replace_block` (or `new`) must be a string".into()),
                },
                None => Err("argument `search_block` (or `old`) must be a non-empty string".into()),
            },
            Err(e) => Err(e),
        },
        Builtin::DeleteFile => match arg(args, "path") {
            Ok(path) => match super::workspace::delete_file(&policy.root, path) {
                Ok(deleted) => {
                    super::repo_map::note_change(&policy.root, path);
                    Ok(deleted)
                }
                Err(err) => Err(err),
            },
            Err(e) => Err(e),
        },
        Builtin::RunCommand => match opt_str(args, "cmd").or_else(|| opt_str(args, "command")) {
            Some(command) => {
                let structured = args.get("cmd").is_some() || args.get("cwd").is_some() || args.get("timeout_secs").is_some();
                if structured {
                    let cwd = opt_str(args, "cwd");
                    let timeout = int_arg(args, "timeout_secs").map(|n| n as u64);
                    match super::workspace::run_command_report(policy, command, cwd, timeout).await {
                        Ok(report) => {
                            let json = report.to_json();
                            if report.timed_out || report.exit_code != 0 { Err(json) } else { Ok(json) }
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    sandbox::run_command(policy, command).await
                }
            }
            None => Err("argument `cmd` (or `command`) must be a string".into()),
        },
        Builtin::Qr => qr_png(args, policy),
        // The hub, the lockdown switch and the telemetry sink live on the tool
        // service, so this tool is executed there and never through the sandbox.
        Builtin::MemorySync => {
            return fail(
                id,
                name,
                "memory_sync runs through the tool service, which owns the repo-memory hub",
            );
        }
    };
    match result {
        Ok(output) => ToolResult { id: id.into(), name: name.into(), ok: true, output },
        Err(output) => fail(id, name, &output),
    }
}

fn qr_png(args: &Value, policy: &SandboxPolicy) -> Result<String, String> {
    let text = arg(args, "text")?;
    if text.is_empty() {
        return Err("text is empty".into());
    }
    let size = args.get("size").and_then(|v| v.as_u64()).unwrap_or(256) as u32;
    let size = size.clamp(256, 1024);
    let png = qr::generate_png(text, size, qrcode::EcLevel::M)?;
    if png.len() > policy.max_write {
        return Err(format!("qr png exceeds {} bytes", policy.max_write));
    }
    let (width, height) = qr::verify_png(&png)?;
    let rel = format!("qr-{}.png", short_name(text));
    let path = sandbox::resolve(&policy.root, &rel)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    std::fs::write(&path, &png).map_err(|error| error.to_string())?;
    let written = std::fs::read(&path).map_err(|error| error.to_string())?;
    qr::verify_png(&written)?;
    Ok(format!("wrote {rel}\nverified png {width}x{height}"))
}

fn short_name(text: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:x}")
}

fn arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("argument `{key}` must be a string"))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str()).filter(|text| !text.is_empty())
}

fn int_arg(args: &Value, key: &str) -> Option<usize> {
    let value = args.get(key)?;
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|n| u64::try_from(n).ok()))
        .map(|n| n as usize)
}

fn fail(id: &str, name: &str, output: &str) -> ToolResult {
    ToolResult { id: id.into(), name: name.into(), ok: false, output: output.into() }
}
