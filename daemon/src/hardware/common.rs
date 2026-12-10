//! Cross-platform hardware adapter stubs.
//!
//! sysinfo covers CPU/RAM on all platforms. GPU telemetry requires
//! vendor tooling that is probed at runtime; missing tooling yields `None`.

use crate::hardware::nic::NicMonitor;
use crate::hardware::traits::{GpuInfo, GpuVendor, HardwareAdapter, HardwareSnapshot};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use sysinfo::System;
use tracing::warn;

static WARNED_NVIDIA_SMI: AtomicBool = AtomicBool::new(false);

pub struct CommonHardwareAdapter {
    /// `spawn_blocking` needs an owned, `'static` capture, so the sampler is
    /// shared rather than borrowed. The lock is only held while sysinfo
    /// counters are read, never across an await.
    nic: Arc<Mutex<NicMonitor>>,
}

impl CommonHardwareAdapter {
    pub fn new() -> Self {
        Self {
            nic: Arc::new(Mutex::new(NicMonitor::new())),
        }
    }
}

impl Default for CommonHardwareAdapter {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl HardwareAdapter for CommonHardwareAdapter {
    async fn snapshot(&self) -> HardwareSnapshot {
        // Probing spawns `nvidia-smi` and walks /proc: keep that off the
        // async worker threads without requiring multi-thread runtime panic guards.
        let nic = Arc::clone(&self.nic);
        tokio::task::spawn_blocking(move || {
            let mut sys = System::new_all();
            sys.refresh_all();
            let cpu_util = sys.global_cpu_usage();
            let gpus = probe_gpus();
            let nic_sample = nic
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .snapshot();
            #[cfg(target_os = "linux")]
            let (cpu_temperature_c, cpu_fan_rpm) =
                cpu_thermal_from_hwmon(std::path::Path::new("/sys/class/hwmon"));
            #[cfg(not(target_os = "linux"))]
            let (cpu_temperature_c, cpu_fan_rpm) = (None, None);
            HardwareSnapshot {
                cpu_utilization_percent: Some(cpu_util),
                cpu_temperature_c,
                cpu_fan_rpm,
                ram_used_bytes: Some(sys.used_memory()),
                ram_total_bytes: Some(sys.total_memory()),
                ram_available_bytes: Some(sys.available_memory()),
                gpus,
                uptime_seconds: None,
                nic: nic_sample,
            }
        })
        .await
        .unwrap_or_default()
    }

    fn name(&self) -> &'static str {
        "common"
    }
}

/// Best-effort GPU probe. Returns empty vec when no vendor tooling is available.
///
/// NVML is tried first because it reports thermal/power throttle flags
/// natively. `nvidia-smi` supplies the fields NVML does not expose here (VRAM,
/// utilization, fan, driver), so the two are merged per GPU index. A host
/// without the NVML library keeps the `nvidia-smi` path unchanged.
fn probe_gpus() -> Vec<GpuInfo> {
    #[allow(unused_mut)]
    let mut out = match nvml_gpus() {
        Some(gpus) => gpus,
        None => probe_nvidia_smi(),
    };
    #[cfg(target_os = "windows")]
    merge_unnamed(&mut out, probe_windows_cim());
    #[cfg(target_os = "macos")]
    if out.is_empty() {
        out.extend(probe_macos_gpu());
    }
    out
}

/// NVML readings mapped onto [`GpuInfo`], with `nvidia-smi` filling the
/// non-thermal columns. `None` means "no NVML here; use the `nvidia-smi` path".
fn nvml_gpus() -> Option<Vec<GpuInfo>> {
    let readings = crate::hardware::nvml::probe_nvml().ok()?;
    if readings.is_empty() {
        return None;
    }
    let smi = probe_nvidia_smi();
    Some(
        readings
            .iter()
            .map(|reading| {
                let mut info = crate::hardware::nvml::normalize_to_gpu_info(reading, reading.index);
                if let Some(smi) = smi.iter().find(|gpu| gpu.index == reading.index) {
                    info.vram_used_bytes = info.vram_used_bytes.or(smi.vram_used_bytes);
                    info.vram_total_bytes = info.vram_total_bytes.or(smi.vram_total_bytes);
                    info.utilization_percent = info.utilization_percent.or(smi.utilization_percent);
                    info.fan_speed_percent = info.fan_speed_percent.or(smi.fan_speed_percent);
                    info.uuid = info.uuid.clone().or_else(|| smi.uuid.clone());
                    info.driver = info.driver.clone().or_else(|| smi.driver.clone());
                    if info.name.is_none() {
                        info.name = smi.name.clone();
                    }
                }
                info
            })
            .collect(),
    )
}


/// `nvidia-smi` is the VRAM source on Windows and Linux. A missing driver tool
/// is an empty list, not an error.
fn probe_nvidia_smi() -> Vec<GpuInfo> {
    let Ok(output) = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=index,uuid,name,memory.used,memory.total,utilization.gpu,temperature.gpu,fan.speed,power.draw,power.limit,driver_version,clocks_throttle_reasons.active",
            "--format=csv,noheader,nounits",
        ])
        .output()
    else {
        if !WARNED_NVIDIA_SMI.swap(true, Ordering::Relaxed) {
            warn!("nvidia-smi not found or not executable; GPU telemetry will be unavailable");
        }
        return Vec::new();
    };
    if !output.status.success() {
        if !WARNED_NVIDIA_SMI.swap(true, Ordering::Relaxed) {
            warn!(
                "nvidia-smi exited with status {:?}; GPU telemetry will be unavailable",
                output.status
            );
        }
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .enumerate()
        .filter_map(|(i, line)| parse_nvidia_smi_line(line, i as u32))
        .collect()
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn merge_unnamed(into: &mut Vec<GpuInfo>, extra: Vec<GpuInfo>) {
    for mut gpu in extra {
        let name = gpu.name.clone().unwrap_or_default();
        let seen = into.iter().any(|have| {
            have.name
                .as_deref()
                .unwrap_or("")
                .eq_ignore_ascii_case(&name)
                && !name.is_empty()
        });
        if seen {
            continue;
        }
        gpu.index = into.len() as u32;
        into.push(gpu);
    }
}

#[cfg(target_os = "windows")]
fn probe_windows_cim() -> Vec<GpuInfo> {
    // One video controller makes ConvertTo-Json emit an object. An array is
    // only produced when Windows has two or more controllers.
    let Ok(output) = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-CimInstance Win32_VideoController | Select-Object Name, AdapterRAM | ConvertTo-Json -Compress",
        ])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    gpus_from_cim_json(&String::from_utf8_lossy(&output.stdout))
}

/// CIM is the fallback when `nvidia-smi` is absent. `AdapterRAM` is a uint32,
/// so cards with 4 GiB or more wrap; those values are discarded instead of
/// reported as capacity.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn gpus_from_cim_json(text: &str) -> Vec<GpuInfo> {
    let text = text.trim().trim_start_matches('\u{feff}');
    if text.is_empty() {
        return Vec::new();
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let entries = match value {
        serde_json::Value::Array(items) => items,
        serde_json::Value::Object(_) => vec![value],
        _ => return Vec::new(),
    };
    entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let name = entry
                .get("Name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if name.is_empty() {
                return None;
            }
            let vendor = guess_vendor(&name);
            Some(GpuInfo {
                index: index as u32,
                vendor,
                name: Some(name),
                vram_total_bytes: cim_adapter_ram_bytes(entry.get("AdapterRAM")),
                memory_type: match vendor {
                    GpuVendor::Nvidia | GpuVendor::Amd => Some("discrete".into()),
                    GpuVendor::Intel | GpuVendor::Apple => Some("unified".into()),
                    GpuVendor::Unknown => None,
                },
                thermal_source: Some("cim".into()),
                ..GpuInfo::default()
            })
        })
        .collect()
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn cim_adapter_ram_bytes(value: Option<&serde_json::Value>) -> Option<u64> {
    let value = value?;
    let bytes = value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|n| u64::try_from(n).ok()))?;
    // Win32_VideoController.AdapterRAM saturates near 4 GiB. 0xFFF00000 is the
    // usual wrapped reading for an 8 GiB card such as an RTX 3050.
    if bytes == 0 || bytes >= 0xF000_0000 {
        None
    } else {
        Some(bytes)
    }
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
                        vram_total_bytes: vram,
                        memory_type: Some("unified".into()),
                        ..GpuInfo::default()
                    });
                }
            }
        }
    }
    out
}

/// One `nvidia-smi` CSV row.
///
/// The current probe asks for index, uuid, name, memory, utilization,
/// temperature, fan, power, power limit, and driver. Older rows without a
/// UUID still parse. Missing or `N/A` cells stay unset.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_nvidia_smi_line(line: &str, fallback_index: u32) -> Option<GpuInfo> {
    let parts: Vec<&str> = line.split(',').map(|s| s.trim()).collect();
    if parts.len() < 6 {
        return None;
    }
    let index = parts[0].parse::<u32>().unwrap_or(fallback_index);
    let extended = parts.get(1).is_some_and(|value| value.starts_with("GPU-"));
    let (uuid, name, used, total, util, temp, fan, power, limit, driver, throttle) = if extended {
        if parts.len() < 7 {
            return None;
        }
        (
            Some(parts[1].to_string()),
            parts[2],
            parts[3],
            parts[4],
            parts[5],
            parts[6],
            parts.get(7).copied(),
            parts.get(8).copied(),
            parts.get(9).copied(),
            parts.get(10).copied(),
            parts.get(11).copied(),
        )
    } else {
        (
            None,
            parts[1],
            parts[2],
            parts[3],
            parts[4],
            parts[5],
            parts.get(6).copied(),
            None,
            None,
            None,
            None,
        )
    };
    let (throttle_reasons, thermally_throttled, power_capped) =
        crate::hardware::nvml::decode_throttle_text(throttle.unwrap_or(""));
    Some(GpuInfo {
        index,
        vendor: GpuVendor::Nvidia,
        name: Some(name.to_string()),
        vram_used_bytes: used.parse::<u64>().ok().map(|m| m * 1024 * 1024),
        vram_total_bytes: total.parse::<u64>().ok().map(|m| m * 1024 * 1024),
        utilization_percent: parse_metric(util),
        temperature_c: parse_metric(temp),
        fan_speed_percent: fan.and_then(parse_metric),
        memory_type: Some("discrete".into()),
        uuid,
        power_watts: power.and_then(parse_metric),
        power_limit_watts: limit.and_then(parse_metric),
        driver: driver
            .map(str::to_string)
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("n/a")),
        thermal_source: Some("nvidia-smi".into()),
        thermally_throttled,
        power_capped,
        throttle_reasons,
    })
}

fn parse_metric(text: &str) -> Option<f32> {
    let t = text.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("n/a") || t.starts_with('[') {
        None
    } else {
        t.parse().ok()
    }
}

/// CPU temperature and fan from hwmon. Temperature prefers `k10temp` Tctl,
/// then `coretemp` Package id 0. Fan RPM is used only when the sensor label
/// names the CPU. Anything else stays unset.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn cpu_thermal_from_hwmon(root: &std::path::Path) -> (Option<f32>, Option<u32>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        warn!(
            "hwmon directory {:?} not readable; CPU temperature/fan telemetry will be unavailable",
            root
        );
        return (None, None);
    };
    let mut temperature = None;
    let mut fan = None;
    for entry in entries.flatten() {
        let dir = entry.path();
        let name = std::fs::read_to_string(dir.join("name")).unwrap_or_default();
        let name = name.trim();
        if temperature.is_none() {
            temperature = match name {
                "k10temp" => labeled_millic(&dir, "Tctl"),
                "coretemp" => labeled_millic(&dir, "Package id 0"),
                _ => None,
            };
        }
        if fan.is_none() {
            fan = labeled_cpu_fan(&dir);
        }
    }
    (temperature, fan)
}

fn labeled_millic(dir: &std::path::Path, want: &str) -> Option<f32> {
    for i in 1..=8 {
        let Ok(label) = std::fs::read_to_string(dir.join(format!("temp{i}_label"))) else {
            continue;
        };
        if label.trim().eq_ignore_ascii_case(want) {
            let raw = std::fs::read_to_string(dir.join(format!("temp{i}_input"))).ok()?;
            let milli: f32 = raw.trim().parse().ok()?;
            return Some(milli / 1000.0);
        }
    }
    None
}

fn labeled_cpu_fan(dir: &std::path::Path) -> Option<u32> {
    let mut first_fan = None;
    for i in 1..=8 {
        let Ok(label) = std::fs::read_to_string(dir.join(format!("fan{i}_label"))) else {
            continue;
        };
        let raw = std::fs::read_to_string(dir.join(format!("fan{i}_input"))).ok()?;
        if first_fan.is_none() {
            first_fan = raw.trim().parse().ok();
        }
        if label.to_lowercase().contains("cpu") {
            return raw.trim().parse().ok();
        }
    }
    first_fan
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn guess_vendor(name: &str) -> GpuVendor {
    let lower = name.to_lowercase();
    if lower.contains("nvidia")
        || lower.contains("geforce")
        || lower.contains("quadro")
        || lower.contains("tesla")
    {
        GpuVendor::Nvidia
    } else if lower.contains("amd") || lower.contains("radeon") {
        GpuVendor::Amd
    } else if lower.contains("intel") || lower.contains("arc") || lower.contains("iris") {
        GpuVendor::Intel
    } else if lower.contains("apple")
        || lower.contains("m1")
        || lower.contains("m2")
        || lower.contains("m3")
        || lower.contains("m4")
    {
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

    #[test]
    fn nvidia_fan_percent_is_kept_and_a_missing_fan_stays_unset() {
        let gpu =
            parse_nvidia_smi_line("0, NVIDIA GeForce RTX 3050, 100, 8192, 0, 32, 48", 9).unwrap();
        assert_eq!(gpu.index, 0);
        assert_eq!(gpu.temperature_c, Some(32.0));
        assert_eq!(gpu.fan_speed_percent, Some(48.0));
        assert_eq!(gpu.vram_total_bytes, Some(8192 * 1024 * 1024));
        assert!(gpu.uuid.is_none());
        let dual = parse_nvidia_smi_line(
            "1, GPU-abc, NVIDIA GeForce RTX 3050, 512, 6144, 10, 70, 40, 45, 70, 550.54",
            0,
        )
        .unwrap();
        assert_eq!(dual.index, 1);
        assert_eq!(dual.uuid.as_deref(), Some("GPU-abc"));
        assert_eq!(dual.power_watts, Some(45.0));
        assert_eq!(dual.power_limit_watts, Some(70.0));
        assert_eq!(dual.driver.as_deref(), Some("550.54"));
        assert_eq!(dual.vram_total_bytes, Some(6144 * 1024 * 1024));
        let stopped =
            parse_nvidia_smi_line("1, NVIDIA GeForce RTX 3050, 0, 8192, 0, 28, 0", 0).unwrap();
        assert_eq!(stopped.fan_speed_percent, Some(0.0));
        let missing =
            parse_nvidia_smi_line("2, NVIDIA GeForce RTX 3050, 0, 8192, 0, 28, [N/A]", 0).unwrap();
        assert_eq!(missing.temperature_c, Some(28.0));
        assert_eq!(missing.fan_speed_percent, None);
        assert!(parse_nvidia_smi_line("short, row", 0).is_none());
    }

    #[test]
    fn one_cim_gpu_object_is_kept_and_a_wrapped_adapter_ram_is_not_capacity() {
        let one = gpus_from_cim_json(
            r#"{"Name":"NVIDIA GeForce RTX 3050","AdapterRAM":4293918720,"VideoMemoryType":2}"#,
        );
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].index, 0);
        assert_eq!(one[0].vendor, GpuVendor::Nvidia);
        assert_eq!(one[0].name.as_deref(), Some("NVIDIA GeForce RTX 3050"));
        assert_eq!(one[0].vram_total_bytes, None);
        assert_eq!(one[0].memory_type.as_deref(), Some("discrete"));

        let two = gpus_from_cim_json(
            r#"[{"Name":"Intel(R) UHD Graphics","AdapterRAM":1073741824},{"Name":"NVIDIA GeForce RTX 3050 Laptop GPU","AdapterRAM":-1024}]"#,
        );
        assert_eq!(two.len(), 2);
        assert_eq!(two[0].vendor, GpuVendor::Intel);
        assert_eq!(two[0].vram_total_bytes, Some(1_073_741_824));
        assert_eq!(two[0].memory_type.as_deref(), Some("unified"));
        assert_eq!(two[1].vendor, GpuVendor::Nvidia);
        assert_eq!(two[1].vram_total_bytes, None);
        assert!(gpus_from_cim_json("").is_empty());
        assert!(gpus_from_cim_json("not json").is_empty());
    }

    #[test]
    fn cim_does_not_duplicate_a_card_nvidia_smi_already_reported() {
        let mut out = vec![GpuInfo {
            index: 0,
            vendor: GpuVendor::Nvidia,
            name: Some("NVIDIA GeForce RTX 3050".into()),
            vram_total_bytes: Some(8 * 1024 * 1024 * 1024),
            ..GpuInfo::default()
        }];
        let cim = gpus_from_cim_json(
            r#"[{"Name":"NVIDIA GeForce RTX 3050","AdapterRAM":4293918720},{"Name":"Intel(R) UHD Graphics","AdapterRAM":1073741824}]"#,
        );
        merge_unnamed(&mut out, cim);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].index, 0);
        assert_eq!(out[0].vram_total_bytes, Some(8 * 1024 * 1024 * 1024));
        assert_eq!(out[1].vendor, GpuVendor::Intel);
        assert_eq!(out[1].index, 1);
    }

    #[test]
    fn k10temp_tctl_is_cpu_temperature_and_only_a_cpu_labeled_fan_counts() {
        let root = std::env::temp_dir().join(format!("lm-swarm-hwmon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let nvme = root.join("hwmon0");
        let cpu = root.join("hwmon1");
        let board = root.join("hwmon2");
        std::fs::create_dir_all(&nvme).unwrap();
        std::fs::create_dir_all(&cpu).unwrap();
        std::fs::create_dir_all(&board).unwrap();
        std::fs::write(nvme.join("name"), "nvme\n").unwrap();
        std::fs::write(nvme.join("temp1_label"), "Composite\n").unwrap();
        std::fs::write(nvme.join("temp1_input"), "30000\n").unwrap();
        std::fs::write(cpu.join("name"), "k10temp\n").unwrap();
        std::fs::write(cpu.join("temp1_label"), "Tctl\n").unwrap();
        std::fs::write(cpu.join("temp1_input"), "45750\n").unwrap();
        std::fs::write(cpu.join("temp3_label"), "Tccd1\n").unwrap();
        std::fs::write(cpu.join("temp3_input"), "34000\n").unwrap();
        std::fs::write(board.join("name"), "nct6687\n").unwrap();
        std::fs::write(board.join("fan1_label"), "CPU Fan\n").unwrap();
        std::fs::write(board.join("fan1_input"), "980\n").unwrap();
        std::fs::write(board.join("fan2_label"), "System Fan\n").unwrap();
        std::fs::write(board.join("fan2_input"), "700\n").unwrap();

        let (temp, fan) = cpu_thermal_from_hwmon(&root);
        assert_eq!(temp, Some(45.75));
        assert_eq!(fan, Some(980));

        std::fs::write(board.join("fan1_label"), "System Fan\n").unwrap();
        let (temp, fan) = cpu_thermal_from_hwmon(&root);
        assert_eq!(temp, Some(45.75));
        // Falls back to the first fan when no fan is labeled "cpu".
        assert_eq!(fan, Some(980));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn live_k10temp_is_read_when_the_sensor_is_present() {
        let root = std::path::Path::new("/sys/class/hwmon");
        let present = std::fs::read_dir(root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                std::fs::read_to_string(entry.path().join("name"))
                    .map(|name| name.trim() == "k10temp")
                    .unwrap_or(false)
            });
        if !present {
            return;
        }
        let (temp, _) = cpu_thermal_from_hwmon(root);
        let temp = temp.expect("k10temp publishes Tctl");
        assert!((10.0..110.0).contains(&temp), "{temp}");
    }
}
