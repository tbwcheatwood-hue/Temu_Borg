//! LM Studio adapter module.
//!
//! `adapter_trait.rs` - `LmsAdapter` trait + `MockLmsAdapter` test double.
//! `cli.rs`        - `lms` CLI wrapper (lifecycle: load/unload/status/list).
//! `rest.rs`       - LM Studio local REST API client (model list fallback).
//! `adapter.rs`    - Combined real adapter (CLI + REST) implementing `LmsAdapter`.

pub mod adapter;
pub mod cli;
pub mod rest;
pub mod adapter_trait;
pub use adapter_trait as lms_trait;

pub use adapter::LmsAdapterImpl;
pub use cli::LmsCli;
pub use lms_trait::{
    BackendCapabilities, CompletionChoice, CompletionResponse, CompletionUsage, InferenceRequest,
    LmsAdapter, LmsError, LmsModel, LmsResult, LmsStatus, Message, StreamChunk,
};
pub use adapter_trait::MockLmsAdapter;
pub use rest::LmsRest;
