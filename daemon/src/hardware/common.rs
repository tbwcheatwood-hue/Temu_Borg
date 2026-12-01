//! Cross-platform hardware adapter stubs.
//!
//! sysinfo covers CPU/RAM on all platforms. GPU telemetry requires
//! vendor tooling that is probed at runtime; missing tooling yields `None`.

use crate::hardware::traits::{GpuInfo, GpuVendor, HardwareAdapter, HardwareSnapshot};
use sysinfo::System;

pub struct CommonHardwareAdapter;

impl CommonHardwareAdapter {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait::async_trait]
impl HardwareAdapter for CommonHardwareAdapter {
    async fn snapshot(&self) -> HardwareSnapshot {
        // Probing spawns `nvidia-smi` and walks /proc: keep that off the
        // async worker threads.
        tokio::task::block_in_place(|| {
            let mut sys = System::new_all();
            sys.refresh_all();
            let cpu_util = sys.global_cpu_usage();
            let gpus = probe_gpus();
            HardwareSnapshot {
                cpu_utilization_percent: Some(cpu_util),
                ram_used_bytes: Some(sys.used_memory() as u64),
                ram_total_bytes: Some(sys.total_memory() as u64),
                gpus,
                uptime_seconds: None,
            }
        })
    }

    fn name(&self) -> &'static str {
        "common"
    }
}

/// Best-effort GPU probe. Returns empty vec when no vendor tooling is available.
fn probe_gpus() -> Vec<GpuInfo> {
    let mut out: Vec<GpuInfo> = Vec::new();
    // Platform-specific probes are attempted below; failures are silent.
    #[cfg(target_os = "windows")]
    {
        out.extend(probe_windows_gpu());
    }
    #[cfg(target_os = "linux")]
    {
        out.extend(probe_linux_gpu());
    }
    #[cfg(target_os = "macos")]
    {
        out.extend(probe_macos_gpu());
    }
    out
}

#[cfg(target_os = "windows")]
fn probe_windows_gpu() -> Vec<GpuInfo> {
    // Attempt WMI/CIM query via PowerShell. Falls back to empty on failure.
    let output = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "Get-CimInstance Win32_VideoController | Select-Object Name, VideoProcessor, AdapterRAM, VideoMemoryType | ConvertTo-Json",
        ])
        .output();
    let Ok(output) = output else {
        return vec![];
    };
    if !output.status.success() {
        return vec![];
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return vec![];
    };
    let arr = match val {
        serde_json::Value::Array(a) => a,
        _ => return vec![],
    };
    let mut out: Vec<GpuInfo> = Vec::new();
    for (i, entry) in arr.into_iter().enumerate() {
        let name = entry.get("Name").and_then(|v| v.as_str()).unwrap_or("unknown").to_string();
        let adapter_ram = entry.get("AdapterRAM").and_then(|v| v.as_u64());
        let vendor = guess_vendor(&name);
        out.push(GpuInfo {
            index: i as u32,
            vendor,
            name: Some(name),
            vram_used_bytes: None,
            vram_total_bytes: adapter_ram,
            utilization_percent: None,
            temperature_c: None,
            memory_type: entry
                .get("VideoMemoryType")
                .and_then(|v| v.as_str())
                .map(|s| if s.contains("Dedicated") { "discrete".into() } else { "unified".into() }),
        });
    }
    out
}

#[cfg(target_os = "linux")]
fn probe_linux_gpu() -> Vec<GpuInfo> {
    let mut out = Vec::new();
    // NVIDIA via nvidia-smi
    if let Ok(o) = std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=index,name,memory.used,memory.total,utilization.gpu,temperature.gpu", "--format=csv,noheader,nounits"])
        .output()
    {
        if o.status.success() {
            for (i, line) in String::from_utf8_lossy(&o.stdout).lines().enumerate() {
                let parts: Vec<&str> = line.split(',').map(|s| s.trim()).collect();
                if parts.len() >= 6 {
                    out.push(GpuInfo {
                        index: i as u32,
                        vendor: GpuVendor::Nvidia,
                        name: Some(parts[1].to_string()),
                        vram_used_bytes: parts[2].parse::<u64>().ok().map(|m| m * 1024 * 1024),
                        vram_total_bytes: parts[3].parse::<u64>().ok().map(|m| m * 1024 * 1024),
                        utilization_percent: parts[4].parse::<f32>().ok(),
                        temperature_c: parts[5].parse::<f32>().ok(),
                        memory_type: Some("discrete".into()),
                    });
                }
            }
        }
    }
    // AMD via rocm-smi
    if let Ok(o) = std::process::Command::new("rocm-smi")
        .args(["--showproductname", "--showmeminfo vram", "--showuse", "--showtemp"])
        .output()
    {
        if o.status.success() {
            // rocm-smi output is text; best-effort parse, mark unknown on failure.
            // Intentionally left unparsed to avoid fabricating values.
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn probe_macos_gpu() -> Vec<GpuInfo> {
    let mut out = Vec::new();
    if let Ok(o) = std::process::Command::new("system_profiler")
        .args(["SPDisplaysDataType", "-json"])
        .output()
    {
        if let Ok(val) =
            serde_json::from_str::<serde_json::Value>(&String::from_utf8_lossy(&o.stdout))
        {
            if let Some(spdata) = val.get("SPDisplaysDataType").and_then(|v| v.as_array()) {
                for (i, entry) in spdata.iter().enumerate() {
                    let name = entry
                        .get("_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string();
                    let vram = entry
                        .get("vram")
                        .and_then(|v| v.as_str())
                        .and_then(|s| {
                            let s = s.replace(" MB", "").replace(',', "");
                            s.parse::<u64>().ok()
                        })
                        .map(|m| m * 1024 * 1024);
                    out.push(GpuInfo {
                        index: i as u32,
                        vendor: GpuVendor::Apple,
                        name: Some(name),
                        vram_used_bytes: None,
                        vram_total_bytes: vram,
                        utilization_percent: None,
                        temperature_c: None,
                        memory_type: Some("unified".into()),
                    });
                }
            }
        }
    }
    out
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn guess_vendor(name: &str) -> GpuVendor {
    let lower = name.to_lowercase();
    if lower.contains("nvidia") || lower.contains("geforce") || lower.contains("quadro") || lower.contains("tesla") {
        GpuVendor::Nvidia
    } else if lower.contains("amd") || lower.contains("radeon") {
        GpuVendor::Amd
    } else if lower.contains("intel") || lower.contains("arc") || lower.contains("iris") {
        GpuVendor::Intel
    } else if lower.contains("apple") || lower.contains("m1") || lower.contains("m2") || lower.contains("m3") || lower.contains("m4") {
        GpuVendor::Apple
    } else {
        GpuVendor::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guess_vendor_known() {
        assert_eq!(guess_vendor("NVIDIA GeForce RTX 4090"), GpuVendor::Nvidia);
        assert_eq!(guess_vendor("AMD Radeon RX 7900 XTX"), GpuVendor::Amd);
        assert_eq!(guess_vendor("Intel Arc A770"), GpuVendor::Intel);
        assert_eq!(guess_vendor("Apple M2 Max"), GpuVendor::Apple);
        assert_eq!(guess_vendor("Mystery Card"), GpuVendor::Unknown);
    }
}
