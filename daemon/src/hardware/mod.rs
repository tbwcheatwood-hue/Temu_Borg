//! Hardware module: adapters + normalized snapshots.

pub mod common;
pub mod nic;
pub mod nvml;
pub mod thermal;
pub mod traits;

pub use common::CommonHardwareAdapter;
pub use nic::{NicCounters, NicMonitor, NicRate};
pub use traits::{
    GpuInfo, GpuVendor, HardwareAdapter, HardwareSnapshot, LinkClass, LinkSample, NicSample,
};
