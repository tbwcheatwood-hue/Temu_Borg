//! Shared orchestration types. These describe work. They do not open a second gateway.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Planner,
    Architect,
    Coder,
    Research,
    Analyst,
    Security,
    Debugging,
    Testing,
    Documentation,
    Judge,
    Synthesizer,
    Supervisor,
}

impl AgentRole {
    /// Roles that may call the shared tool runtime. Judges and the supervisor
    /// stay on verdict text; the engine feeds them the tool evidence instead of
    /// a second tool loop. The synthesizer may run tools so a general request
    /// that needs a file, image, or command is not reduced to prose.
    pub fn runs_tools(self) -> bool {
        !matches!(self, Self::Judge | Self::Supervisor)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planner => "planner",
            Self::Architect => "architect",
            Self::Coder => "coder",
            Self::Research => "research",
            Self::Analyst => "analyst",
            Self::Security => "security",
            Self::Debugging => "debugging",
            Self::Testing => "testing",
            Self::Documentation => "documentation",
            Self::Judge => "judge",
            Self::Synthesizer => "synthesizer",
            Self::Supervisor => "supervisor",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    General,
    Code,
    Architecture,
    Research,
    Summary,
    Security,
    Testing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    Low,
    Medium,
    High,
    Destructive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgeKind {
    Correctness,
    Security,
    Architecture,
    Quality,
}

impl JudgeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Correctness => "correctness",
            Self::Security => "security",
            Self::Architecture => "architecture",
            Self::Quality => "quality",
        }
    }

    /// Quality is advisory. The quorum counts the other three.
    pub fn primary(self) -> bool {
        !matches!(self, Self::Quality)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    Conditional,
    Uncertain,
}

impl Verdict {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_uppercase().as_str() {
            "PASS" => Some(Self::Pass),
            "FAIL" => Some(Self::Fail),
            "CONDITIONAL" => Some(Self::Conditional),
            "UNCERTAIN" => Some(Self::Uncertain),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeState {
    Pending,
    Running,
    Completed,
    Failed,
    Skipped,
}

/// A task that is not finished until a tool produces a checked artifact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Qr,
    File,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Class {
    pub kind: TaskKind,
    pub risk: Risk,
    pub complex: bool,
    /// Missing on checkpoints written before artifact checks existed.
    #[serde(default)]
    pub artifact: Option<ArtifactKind>,
}

/// One step in a generated workflow. The graph is a DAG: dependencies name earlier ids.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NodeSpec {
    pub id: String,
    pub role: AgentRole,
    pub depends_on: Vec<String>,
    pub depth: u32,
    pub judge: Option<JudgeKind>,
}

#[derive(Clone, Debug)]
pub struct TaskRequest {
    pub id: Option<String>,
    pub prompt: String,
    pub mode: crate::config::OrchestratorMode,
    pub preferred_model: Option<String>,
    pub max_tokens: u32,
    /// When true, tool-capable roles use the existing interactive tool loop.
    pub tools: bool,
}
