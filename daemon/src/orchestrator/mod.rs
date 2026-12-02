//! Intelligent orchestration on top of the existing gateway.
//!
//! Direct chat stays on the gateway. This module plans, places, judges, and
//! stops work. It does not discover peers, own a second model registry, or
//! open another inference port.

pub mod breaker;
pub mod consensus;
pub mod engine;
pub mod gpu;
pub mod plan;
pub mod select;
pub mod types;

pub use engine::{devices_from_hardware, Completer, CompleteRequest, CompleteResponse, Event, Orchestrator, ToolEvidence, Workflow};
pub use gpu::GpuDevice;
pub use select::ModelCand;
pub use types::TaskRequest;
