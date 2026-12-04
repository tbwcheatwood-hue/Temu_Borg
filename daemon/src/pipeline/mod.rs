//! Multi-agent pipeline executor with Pre-Flight Capability Gate,
//! compact shared scratchpad (`PipelineContext`), bounded critique loops,
//! parallel fan-out, Sticky KV-Cache Affinity, and live SSE streaming.

pub mod executor;
pub mod preflight;
pub mod schema;
pub mod yaml;

pub use executor::{PipelineExecutor, PipelineRunSnapshot, StageCompleter, StageCompletionOutput};
pub use preflight::{run_preflight, MissingCapability, PreflightReport};
pub use schema::{
    architect_coder_critic_preset, ParallelGroup, PipelineContext, PipelineEvent, PipelineSpec,
    PipelineStep, StageArtifact, StageSpec, ToolTraceEntry,
};
pub use yaml::parse_yaml_or_json;
