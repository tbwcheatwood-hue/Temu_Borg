//! Tool calling: one internal call format, native and assisted loops,
//! sandboxed execution, and MCP.

pub mod agent;
pub mod approval;
pub mod assemble;
pub mod builtin;
pub mod capability;
pub mod extract;
pub mod format;
pub mod harness;
pub mod ide_loop;
pub mod infer;
pub mod prompt;
pub mod qr;
pub mod repo_map;
pub mod registry;
pub mod sandbox;
pub mod schema;
pub mod service;
pub mod workspace;

pub use registry::{Tool, ToolRegistry};
pub use service::ToolService;
