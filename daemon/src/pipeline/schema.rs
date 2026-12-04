//! Pipeline schema, compact shared scratchpad (`PipelineContext`),
//! built-in presets, and live SSE event definitions.

use crate::mcp::distributed::PermissionTier;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineSpec {
    #[serde(default = "default_pipeline_name")]
    pub name: String,
    #[serde(default = "default_max_iterations")]
    pub max_iterations: u32,
    #[serde(default = "default_true")]
    pub require_approval_for_mutating: bool,
    #[serde(default)]
    pub strict_roles: bool,
    #[serde(default)]
    pub stages: Vec<PipelineStep>,
}

fn default_pipeline_name() -> String {
    "custom-pipeline".into()
}
fn default_max_iterations() -> u32 {
    3
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PipelineStep {
    Parallel(ParallelGroup),
    Stage(StageSpec),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParallelGroup {
    pub group_id: String,
    pub parallel: Vec<StageSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageSpec {
    pub stage_id: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub preferred_model: Option<String>,
    #[serde(default)]
    pub required_mcp_tools: Vec<String>,
    #[serde(default)]
    pub required_os: Option<String>,
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default)]
    pub input_template: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u64,
    #[serde(default)]
    pub loop_back_to: Option<String>,
    #[serde(default)]
    pub max_iterations: Option<u32>,
}

fn default_timeout_ms() -> u64 {
    60_000
}
fn default_max_tokens() -> u64 {
    2048
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageArtifact {
    pub stage_id: String,
    pub role: String,
    pub node_id: String,
    pub node_name: String,
    pub model: String,
    pub iteration: u32,
    pub affinity_hit: bool,
    pub status: String,
    pub summary: String,
    pub output: String,
    pub latency_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolTraceEntry {
    pub stage_id: String,
    pub tool: String,
    pub target_node_id: String,
    pub permission_tier: PermissionTier,
    pub approved: bool,
    pub ok: bool,
    pub latency_ms: u64,
    pub output: String,
}

/// Compact shared scratchpad passed between pipeline stages instead of raw chat history.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PipelineContext {
    pub goal: String,
    pub artifacts: HashMap<String, StageArtifact>,
    pub tool_outputs: Vec<ToolTraceEntry>,
    pub summaries: Vec<String>,
    pub critique_feedback: Option<String>,
    pub iterations: HashMap<String, u32>,
    pub loop_limit_reached: bool,
}

impl PipelineContext {
    pub fn render_template(&self, template: &str) -> String {
        if template.trim().is_empty() {
            return self.compact_prompt();
        }
        let mut rendered = template.replace("{{goal}}", &self.goal);
        rendered = rendered.replace(
            "{{critique_feedback}}",
            self.critique_feedback.as_deref().unwrap_or(""),
        );
        rendered = rendered.replace("{{summaries}}", &self.summaries.join("\n"));
        for (stage_id, art) in &self.artifacts {
            let key = format!("{{{{{stage_id}}}}}",);
            rendered = rendered.replace(&key, &art.summary);
            let out_key = format!("{{{{{stage_id}.output}}}}");
            rendered = rendered.replace(&out_key, &art.output);
        }
        if !self.tool_outputs.is_empty() {
            let tool_text: Vec<String> = self
                .tool_outputs
                .iter()
                .rev()
                .take(4)
                .map(|t| format!("[{} on {} ok={}] {}", t.tool, t.target_node_id, t.ok, clip_str(&t.output, 600)))
                .collect();
            rendered = rendered.replace("{{tool_outputs}}", &tool_text.join("\n"));
        } else {
            rendered = rendered.replace("{{tool_outputs}}", "");
        }
        rendered
    }

    pub fn compact_prompt(&self) -> String {
        let mut parts = vec![format!("Goal: {}", self.goal)];
        if !self.summaries.is_empty() {
            parts.push(format!("Prior stage summaries:\n{}", self.summaries.join("\n")));
        }
        if let Some(ref fb) = self.critique_feedback {
            parts.push(format!("Critic feedback to address:\n{fb}"));
        }
        parts.join("\n\n")
    }
}

pub fn clip_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

/// Live SSE/WebSocket events emitted by the multi-agent pipeline executor.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum PipelineEvent {
    PreflightResult {
        run_id: String,
        ok: bool,
        checked_nodes: usize,
        eligible_nodes: usize,
        missing_capabilities: Vec<crate::pipeline::preflight::MissingCapability>,
        stage_assignments: HashMap<String, String>,
    },
    PipelineStarted {
        run_id: String,
        name: String,
        max_iterations: u32,
    },
    StageAssigned {
        run_id: String,
        stage_id: String,
        role: String,
        node_id: String,
        node_name: String,
        model: String,
        affinity_hit: bool,
        iteration: u32,
    },
    ToolCallDispatched {
        run_id: String,
        stage_id: String,
        tool: String,
        target_node_id: String,
        permission_tier: PermissionTier,
        args: Value,
    },
    ToolCallApprovalNeeded {
        run_id: String,
        stage_id: String,
        approval_id: String,
        tool: String,
        target_node_id: String,
        permission_tier: PermissionTier,
        args: Value,
    },
    ToolCallResult {
        run_id: String,
        stage_id: String,
        tool: String,
        target_node_id: String,
        ok: bool,
        latency_ms: u64,
        output: String,
        truncated: bool,
    },
    TokenChunk {
        run_id: String,
        stage_id: String,
        delta: String,
    },
    LoopRetry {
        run_id: String,
        from_stage_id: String,
        to_stage_id: String,
        iteration: u32,
        max_iterations: u32,
        reason: String,
    },
    NodeFailover {
        run_id: String,
        stage_id: String,
        failed_node_id: String,
        new_node_id: Option<String>,
        reason: String,
    },
    PipelineFinished {
        run_id: String,
        ok: bool,
        loop_limit_reached: bool,
        final_artifact: Option<Box<StageArtifact>>,
        error: Option<String>,
        context: Box<PipelineContext>,
    },
}

/// Built-in `Architect -> Coder -> Critic` preset with bounded loop (`max_iterations = 3`).
pub fn architect_coder_critic_preset() -> PipelineSpec {
    PipelineSpec {
        name: "Architect -> Coder -> Critic".into(),
        max_iterations: 3,
        require_approval_for_mutating: true,
        strict_roles: false,
        stages: vec![
            PipelineStep::Stage(StageSpec {
                stage_id: "architect".into(),
                role: "architect".into(),
                preferred_model: None,
                required_mcp_tools: Vec::new(),
                required_os: None,
                system_prompt: "You are the Architect. Produce a concise implementation specification with files, interfaces, and edge cases.".into(),
                input_template: "Goal:\n{{goal}}\n\nProduce a concise architectural plan.".into(),
                timeout_ms: 60_000,
                max_tokens: 1536,
                loop_back_to: None,
                max_iterations: None,
            }),
            PipelineStep::Stage(StageSpec {
                stage_id: "coder".into(),
                role: "coder".into(),
                preferred_model: None,
                required_mcp_tools: Vec::new(),
                required_os: None,
                system_prompt: "You are the Coder. Implement the Architect's specification cleanly and address any Critic feedback.".into(),
                input_template: "Goal:\n{{goal}}\n\nArchitecture:\n{{architect}}\n\nCritic feedback (if any):\n{{critique_feedback}}".into(),
                timeout_ms: 90_000,
                max_tokens: 2048,
                loop_back_to: None,
                max_iterations: None,
            }),
            PipelineStep::Stage(StageSpec {
                stage_id: "critic".into(),
                role: "critic".into(),
                preferred_model: None,
                required_mcp_tools: Vec::new(),
                required_os: None,
                system_prompt: "You are the Critic. Review the Coder's output against the Architecture. Reply with JSON {\"status\":\"approve\"|\"revise\",\"feedback\":\"...\"}.".into(),
                input_template: "Goal:\n{{goal}}\n\nArchitecture:\n{{architect}}\n\nCoder output:\n{{coder.output}}".into(),
                timeout_ms: 60_000,
                max_tokens: 1024,
                loop_back_to: Some("coder".into()),
                max_iterations: Some(3),
            }),
        ],
    }
}
