//! Integrated IDE surface: file explorer and terminal.
//!
//! These endpoints sit on the operator/admin surface and are intentionally
//! separate from the inference/data plane. Telemetry and UI never block
//! inference: file and terminal work runs on its own tasks.

pub mod checkpoint;
pub mod fs;
pub mod patch;
pub mod tail;
pub mod terminal;
