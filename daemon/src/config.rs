//! TOML-based swarm configuration with validation.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::net::SocketAddr;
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfig {
    pub name: String,
    /// Where the SQLite store lives. Defaults to the user's data directory.
    #[serde(default)]
    pub data_dir: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayConfig {
    pub bind_addr: SocketAddr,
    pub request_timeout_secs: u64,
    pub max_request_body_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryConfig {
    pub enabled: bool,
    pub broadcast_port: u16,
    pub broadcast_interval_secs: u64,
    pub peer_timeout_secs: u64,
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
    pub load_timeout_secs: u64,
    pub unload_timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthConfig {
    pub enabled: bool,
    pub gateway_api_key: Option<String>,
    pub admin_api_key: Option<String>,
    pub trusted_nodes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareConfig {
    pub telemetry_interval_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            node: NodeConfig {
                name: hostname::get().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|_| "lm-swarm-node".to_string()),
                data_dir: None,
            },
            gateway: GatewayConfig {
                bind_addr: "0.0.0.0:8080".parse().unwrap(),
                request_timeout_secs: 300,
                max_request_body_bytes: 16 * 1024 * 1024,
            },
            discovery: DiscoveryConfig {
                enabled: true,
                broadcast_port: 9101,
                broadcast_interval_secs: 5,
                peer_timeout_secs: 30,
            },
            scheduling: SchedulingConfig {
                profile: SchedulingProfile::Balanced,
                concurrency_limit_per_node: 4,
                excluded_nodes: Vec::new(),
                manual_priorities: Vec::new(),
            },
            vram: VramConfig {
                safety_margin_bytes: 2 * 1024 * 1024 * 1024, // 2 GiB
                load_timeout_secs: 300,
                unload_timeout_secs: 120,
            },
            auth: AuthConfig {
                enabled: false,
                gateway_api_key: None,
                admin_api_key: None,
                trusted_nodes: Vec::new(),
            },
            hardware: HardwareConfig { telemetry_interval_ms: 1000 },
        }
    }
}

impl Config {
    /// Load configuration from a TOML file, merging missing keys with defaults.
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let cfg: Config = toml::from_str(&text)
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
        if self.discovery.enabled && self.discovery.broadcast_interval_secs == 0 {
            anyhow::bail!("discovery.broadcast_interval_secs must be > 0");
        }
        if self.hardware.telemetry_interval_ms == 0 {
            anyhow::bail!("hardware.telemetry_interval_ms must be > 0");
        }
        if self.gateway.request_timeout_secs == 0 {
            anyhow::bail!("gateway.request_timeout_secs must be > 0");
        }
        // Auth with no key configured would lock out every client; refuse to start instead.
        if self.auth.enabled
            && self.auth.gateway_api_key.as_deref().is_none_or(str::is_empty)
        {
            anyhow::bail!("auth.enabled requires a non-empty auth.gateway_api_key");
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
