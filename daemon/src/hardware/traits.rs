//! Hardware abstraction: normalized schema + per-platform adapter trait.
//!
//! Metrics that are unavailable on a platform are `None`, never fabricated.

use serde::{Deserialize, Serialize};

/// Normalized hardware snapshot reported by a node every telemetry interval.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HardwareSnapshot {
    pub cpu_utilization_percent: Option<f32>,
    pub cpu_temperature_c: Option<f32>,
    pub cpu_fan_rpm: Option<u32>,
    pub ram_used_bytes: Option<u64>,
    pub ram_total_bytes: Option<u64>,
    /// Bytes the OS reports as available to new allocations. Missing when the probe did not measure it.
    #[serde(default)]
    pub ram_available_bytes: Option<u64>,
    pub gpus: Vec<GpuInfo>,
    pub uptime_seconds: Option<u64>,
    /// Per-interval NIC throughput. Absent until two counter samples exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nic: Option<NicSample>,
}

/// Per-interval network throughput for the node's physical NICs.
///
/// `rx_bps` / `tx_bps` are byte-per-second rates computed from two
/// consecutive `sysinfo` counter readings, so a single snapshot never invents
/// a rate. `link_speed_mbps` is only set when the OS reports it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct NicSample {
    pub rx_bps: u64,
    pub tx_bps: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_speed_mbps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saturation_percent: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct GpuInfo {
    pub index: u32,
    pub vendor: GpuVendor,
    pub name: Option<String>,
    pub vram_used_bytes: Option<u64>,
    pub vram_total_bytes: Option<u64>,
    pub utilization_percent: Option<f32>,
    pub temperature_c: Option<f32>,
    /// Percent of the card's intended fan speed. RPM is not what the vendor tool reports.
    pub fan_speed_percent: Option<f32>,
    pub memory_type: Option<String>, // "discrete" | "unified"
    /// Vendor UUID when the probe reports one. Never invented.
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub power_watts: Option<f32>,
    #[serde(default)]
    pub power_limit_watts: Option<f32>,
    #[serde(default)]
    pub driver: Option<String>,
    /// True when the driver reports an active thermal slowdown (`hw_thermal_slowdown`
    /// / `sw_thermal_slowdown`) or the card sits at/over the configured hot limit.
    #[serde(default)]
    pub thermally_throttled: bool,
    /// True when the card is pinned at its power limit and clocks back.
    #[serde(default)]
    pub power_capped: bool,
    /// Machine-readable reasons, e.g. `["sw_power_cap", "hw_thermal_slowdown"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub throttle_reasons: Vec<String>,
    /// Where the thermal/power numbers came from: `nvml`, `nvidia-smi`, `sysfs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thermal_source: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    Apple,
    #[default]
    Unknown,
}

impl std::fmt::Display for GpuVendor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GpuVendor::Nvidia => write!(f, "nvidia"),
            GpuVendor::Amd => write!(f, "amd"),
            GpuVendor::Intel => write!(f, "intel"),
            GpuVendor::Apple => write!(f, "apple"),
            GpuVendor::Unknown => write!(f, "unknown"),
        }
    }
}

/// Telemetry sample for rolling historical data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySample {
    pub node_id: String,
    pub timestamp: i64,
    pub hardware: HardwareSnapshot,
    pub link: Option<LinkSample>,
    pub inference: Option<InferenceSample>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LinkSample {
    pub peer_node_id: String,
    pub latency_ms: f32,
    pub bandwidth_mbps: f32,
    pub class: LinkClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter_ms: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packet_loss_ratio: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_score: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LinkClass {
    #[serde(rename = "10GbE")]
    TenGbE,
    #[serde(rename = "2.5GbE")]
    G2_5,
    #[serde(rename = "1GbE")]
    GigE,
    #[serde(rename = "Wi-Fi")]
    Wifi,
    #[default]
    #[serde(rename = "other")]
    Other,
}

impl std::fmt::Display for LinkClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LinkClass::TenGbE => write!(f, "10GbE"),
            LinkClass::G2_5 => write!(f, "2.5GbE"),
            LinkClass::GigE => write!(f, "1GbE"),
            LinkClass::Wifi => write!(f, "Wi-Fi"),
            LinkClass::Other => write!(f, "other"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InferenceSample {
    pub tokens_per_sec: Option<f32>,
    pub queue_depth: Option<u32>,
    pub active_requests: Option<u32>,
    pub active_model: Option<String>,
    pub load_state: Option<String>,
}

#[async_trait::async_trait]
pub trait HardwareAdapter: Send + Sync + 'static {
    async fn snapshot(&self) -> HardwareSnapshot;
    fn name(&self) -> &'static str;
}
