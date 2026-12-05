//! Categories of local tools. An empty allow-list means every category is on.
//! Model-native function calling is tracked separately on `ModelCapabilities`.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Capability {
    QrGeneration,
    ImageProcessing,
    DocumentGeneration,
    CodeExecution,
    WebSearch,
    FileOperations,
    DataAnalysis,
    ImageGeneration,
    DatabaseOperations,
}

impl Capability {
    pub fn key(self) -> &'static str {
        match self {
            Self::QrGeneration => "qr",
            Self::ImageProcessing => "image",
            Self::DocumentGeneration => "document",
            Self::CodeExecution => "code",
            Self::WebSearch => "web",
            Self::FileOperations => "file",
            Self::DataAnalysis => "data",
            Self::ImageGeneration => "image-generation",
            Self::DatabaseOperations => "database",
        }
    }

    pub fn tool_names(self) -> &'static [&'static str] {
        match self {
            Self::FileOperations => &[
                "list_dir",
                "list_files",
                "search_code",
                "read_file",
                "write_file",
                "edit_file",
                "delete_file",
            ],
            Self::CodeExecution => &["run_command"],
            Self::QrGeneration => &["qr_generate"],
            _ => &[],
        }
    }
}

pub fn all() -> Vec<Capability> {
    vec![
        Capability::QrGeneration,
        Capability::ImageProcessing,
        Capability::DocumentGeneration,
        Capability::CodeExecution,
        Capability::WebSearch,
        Capability::FileOperations,
        Capability::DataAnalysis,
        Capability::ImageGeneration,
        Capability::DatabaseOperations,
    ]
}

/// `enabled` empty allows every tool. Otherwise the tool must belong to a
/// named category, or be an MCP tool when `mcp` is listed.
pub fn tool_allowed(enabled: &[String], tool: &str) -> bool {
    if enabled.is_empty() {
        return true;
    }
    if tool.starts_with("mcp_") {
        return enabled.iter().any(|name| name == "mcp");
    }
    all().into_iter().any(|capability| {
        enabled.iter().any(|name| name == capability.key()) && capability.tool_names().contains(&tool)
    })
}
