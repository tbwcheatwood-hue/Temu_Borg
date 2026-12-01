//! TOML-based swarm configuration with validation.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

/// Top-level swarm configuration loaded from `lm-swarm.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub node: NodeConfig,
    pub gateway: GatewayConfig,
    pub discovery: DiscoveryConfig,
    pub scheduling: SchedulingConfig,
    pub vram: VramConfig,
    pub auth: AuthConfig,
    pub hardware: HardwareConfig,
    pub telemetry: TelemetryConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfig {
    pub name: String,
    pub listen_addr: SocketAddr,
    pub manual_peers: Vec<String>,
    pub bind_interface: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayConfig {
    pub bind_addr: SocketAddr,
    pub openai_prefix: String,
    pub request_timeout_secs: u64,
    pub max_request_body_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryConfig {
    pub enabled: bool,
    pub broadcast_port: u16,
    pub m_dns_port: u16,
    pub broadcast_interval_secs: u64,
    pub peer_timeout_secs: u64,
    pub probe_timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulingConfig {
    pub profile: SchedulingProfile,
    pub concurrency_limit_per_node: usize,
    pub excluded_nodes: Vec<String>,
    pub manual_priorities: Vec<ManualNodePriority>,
}

#[derive(Debug, Clone)]
pub enum SchedulingProfile {
    PerformanceFirst,
    LowestLatency,
    Balanced,
    VramConservation,
    ModelAffinity,
    Manual,
}

impl Default for SchedulingProfile {
    fn default() -> Self {
        SchedulingProfile::Balanced
    }
}

impl<'de> Deserialize<'de> for SchedulingProfile {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.to_lowercase().as_str() {
            "performance-first" => Ok(SchedulingProfile::PerformanceFirst),
            "lowest-latency" => Ok(SchedulingProfile::LowestLatency),
            "balanced" => Ok(SchedulingProfile::Balanced),
            "vram-conservation" => Ok(SchedulingProfile::VramConservation),
            "model-affinity" => Ok(SchedulingProfile::ModelAffinity),
            "manual" => Ok(SchedulingProfile::Manual),
            other => Err(serde::de::Error::custom(format!(
                "unknown scheduling profile: {other}"
            ))),
        }
    }
}

impl Serialize for SchedulingProfile {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let s = match self {
            SchedulingProfile::PerformanceFirst => "performance-first",
            SchedulingProfile::LowestLatency => "lowest-latency",
            SchedulingProfile::Balanced => "balanced",
            SchedulingProfile::VramConservation => "vram-conservation",
            SchedulingProfile::ModelAffinity => "model-affinity",
            SchedulingProfile::Manual => "manual",
        };
        serializer.serialize_str(s)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualNodePriority {
    pub node_id: String,
    pub priority: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VramConfig {
    pub safety_margin_bytes: u64,
    pub reserve_bytes: u64,
    pub load_timeout_secs: u64,
    pub unload_timeout_secs: u64,
    pub oom_protection: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthConfig {
    pub enabled: bool,
    pub gateway_api_key: Option<String>,
    pub admin_api_key: Option<String>,
    pub trusted_nodes: Vec<String>,
    pub require_pairing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareConfig {
    pub enabled: bool,
    pub telemetry_interval_ms: u64,
    pub gpu_temperature_limit_c: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryConfig {
    pub enabled: bool,
    pub interval_ms: u64,
    pub ws_path: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            node: NodeConfig {
                name: hostname::get().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|_| "lm-swarm-node".to_string()),
                listen_addr: "0.0.0.0:9100".parse().unwrap(),
                manual_peers: Vec::new(),
                bind_interface: None,
            },
            gateway: GatewayConfig {
                bind_addr: "0.0.0.0:8080".parse().unwrap(),
                openai_prefix: "/v1".to_string(),
                request_timeout_secs: 300,
                max_request_body_bytes: 16 * 1024 * 1024,
            },
            discovery: DiscoveryConfig {
                enabled: true,
                broadcast_port: 9101,
                m_dns_port: 5353,
                broadcast_interval_secs: 5,
                peer_timeout_secs: 30,
                probe_timeout_ms: 5000,
            },
            scheduling: SchedulingConfig {
                profile: SchedulingProfile::Balanced,
                concurrency_limit_per_node: 4,
                excluded_nodes: Vec::new(),
                manual_priorities: Vec::new(),
            },
            vram: VramConfig {
                safety_margin_bytes: 2 * 1024 * 1024 * 1024, // 2 GiB
                reserve_bytes: 1 * 1024 * 1024 * 1024,       // 1 GiB
                load_timeout_secs: 300,
                unload_timeout_secs: 120,
                oom_protection: true,
            },
            auth: AuthConfig {
                enabled: false,
                gateway_api_key: None,
                admin_api_key: None,
                trusted_nodes: Vec::new(),
                require_pairing: true,
            },
            hardware: HardwareConfig {
                enabled: true,
                telemetry_interval_ms: 1000,
                gpu_temperature_limit_c: None,
            },
            telemetry: TelemetryConfig {
                enabled: true,
                interval_ms: 1000,
                ws_path: "/telemetry".to_string(),
            },
        }
    }
}

impl Config {
    /// Load configuration from a TOML file, merging missing keys with defaults.
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text)
            .with_context(|| format!("parsing config {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Write default configuration to a TOML file.
    pub fn write_default(path: &Path) -> Result<()> {
        let cfg = Config::default();
        let text = toml::to_string_pretty(&cfg)
            .context("serializing default config")?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).context("creating config directory")?;
        }
        fs::write(path, text).context("writing config file")?;
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        if self.node.name.is_empty() {
            anyhow::bail!("node.name must not be empty");
        }
        if self.vram.safety_margin_bytes == 0 {
            anyhow::bail!("vram.safety_margin_bytes must be > 0");
        }
        if self.discovery.peer_timeout_secs == 0 {
            anyhow::bail!("discovery.peer_timeout_secs must be > 0");
        }
        Ok(())
    }
}

pub fn default_config_path() -> Result<PathBuf> {
    dirs_next::config_dir()
        .ok_or_else(|| anyhow::anyhow!("cannot locate config directory"))
        .map(|d| d.join("lm-swarm").join("lm-swarm.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn round_trip_default_config() {
        let cfg = Config::default();
        let toml = toml::to_string(&cfg).unwrap();
        let parsed: Config = toml::from_str(&toml).unwrap();
        assert_eq!(cfg.node.name, parsed.node.name);
        assert_eq!(cfg.gateway.bind_addr.to_string(), parsed.gateway.bind_addr.to_string());
    }

    #[test]
    fn write_and_load_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lm-swarm.toml");
        Config::write_default(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert!(!loaded.node.name.is_empty());
    }
}
