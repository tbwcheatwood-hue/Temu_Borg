//! Built-in tools the agent can run without a network service.

use super::format::ToolResult;
use super::sandbox::{self, SandboxPolicy};
use crate::tools::qr;
use crate::tools::registry::Tool;
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builtin {
    ListDir,
    ReadFile,
    WriteFile,
    EditFile,
    RunCommand,
    Qr,
}

impl Builtin {
    pub fn name(self) -> &'static str {
        match self {
            Self::ListDir => "list_dir",
            Self::ReadFile => "read_file",
            Self::WriteFile => "write_file",
            Self::EditFile => "edit_file",
            Self::RunCommand => "run_command",
            Self::Qr => "qr_generate",
        }
    }

    pub fn definition(self) -> Tool {
        let (description, parameters, permissions, timeout, safety) = match self {
            Self::ListDir => (
                "List files and directories inside the workspace.",
                json!({"type":"object","properties":{"path":{"type":"string","description":"Relative directory. Use . for the workspace root."}},"required":["path"]}),
                vec!["fs.read".into()],
                15,
                crate::tools::registry::ToolSafety::ReadOnly,
            ),
            Self::ReadFile => (
                "Read a UTF-8 text file inside the workspace.",
                json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
                vec!["fs.read".into()],
                15,
                crate::tools::registry::ToolSafety::ReadOnly,
            ),
            Self::WriteFile => (
                "Create or replace a file inside the workspace.",
                json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}),
                vec!["fs.write".into()],
                15,
                crate::tools::registry::ToolSafety::HighRisk,
            ),
            Self::EditFile => (
                "Replace one unique snippet in a workspace file.",
                json!({"type":"object","properties":{"path":{"type":"string"},"old":{"type":"string"},"new":{"type":"string"}},"required":["path","old","new"]}),
                vec!["fs.write".into()],
                15,
                crate::tools::registry::ToolSafety::ModerateRisk,
            ),
            Self::RunCommand => (
                "Run a shell command inside bubblewrap when it is installed. The host shell stays off unless tools.allow_host_shell is set.",
                json!({"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}),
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
        &[Self::ListDir, Self::ReadFile, Self::WriteFile, Self::EditFile, Self::RunCommand, Self::Qr]
    }
}

pub async fn run(kind: Builtin, id: &str, args: &Value, policy: &SandboxPolicy) -> ToolResult {
    let name = kind.name();
    if kind.definition().permissions.iter().any(|p| policy.denied.iter().any(|d| d == p)) {
        return fail(id, name, "this tool is disabled by permission policy");
    }
    let result = match kind {
        Builtin::ListDir => arg(args, "path").and_then(|path| sandbox::list_dir(&policy.root, path)),
        Builtin::ReadFile => arg(args, "path").and_then(|path| sandbox::read_file(&policy.root, path, policy.max_output)),
        Builtin::WriteFile => match (arg(args, "path"), arg(args, "content")) {
            (Ok(path), Ok(content)) => sandbox::write_file(&policy.root, path, content, policy.max_write),
            (Err(e), _) | (_, Err(e)) => Err(e),
        },
        Builtin::EditFile => match (arg(args, "path"), arg(args, "old"), arg(args, "new")) {
            (Ok(path), Ok(old), Ok(new)) => sandbox::edit_file(&policy.root, path, old, new, policy.max_write),
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => Err(e),
        },
        Builtin::RunCommand => match arg(args, "command") {
            Ok(command) => sandbox::run_command(policy, command).await,
            Err(e) => Err(e),
        },
        Builtin::Qr => qr_png(args, policy),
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

fn fail(id: &str, name: &str, output: &str) -> ToolResult {
    ToolResult { id: id.into(), name: name.into(), ok: false, output: output.into() }
}
