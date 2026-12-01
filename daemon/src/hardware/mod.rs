//! Hardware module: adapters + normalized snapshots.

pub mod common;
pub mod traits;

pub use common::CommonHardwareAdapter;
pub use traits::{GpuInfo, GpuVendor, HardwareAdapter, HardwareSnapshot, LinkClass, LinkSample};
