//! Native NVIDIA Management Library (NVML) polling, loaded at runtime.
//!
//! The daemon does not link against NVML: the driver library is opened with
//! `libloading` on first use and dropped afterwards. A host without a driver,
//! or without the symbol set, gets [`NvmlError::Unavailable`] and the caller
//! falls back to `nvidia-smi` + sysfs. Nothing here panics on a missing
//! library.
//!
//! Only struct-free NVML calls are used, so the ABI cannot drift underneath a
//! versioned struct layout: every call writes a scalar (`u32`/`u64`).

use crate::hardware::traits::{GpuInfo, GpuVendor};
use libloading::Library;
use std::ffi::c_void;
use std::fmt;

/// NVML success code. Every other value is a failure code.
pub const NVML_SUCCESS: i32 = 0;

const NVML_TEMPERATURE_GPU: i32 = 0;
const NVML_DEVICE_NAME_BUFFER: usize = 96;

// `nvmlClocksThrottleReason*` bit flags, NVIDIA NVML API reference.
const THROTTLE_GPU_IDLE: u64 = 0x0000_0001;
const THROTTLE_APPLICATIONS_CLOCKS: u64 = 0x0000_0002;
const THROTTLE_SW_POWER_CAP: u64 = 0x0000_0004;
const THROTTLE_HW_SLOWDOWN: u64 = 0x0000_0008;
const THROTTLE_SYNC_BOOST: u64 = 0x0000_0010;
const THROTTLE_SW_THERMAL: u64 = 0x0000_0020;
const THROTTLE_HW_THERMAL: u64 = 0x0000_0040;
const THROTTLE_HW_POWER_BRAKE: u64 = 0x0000_0080;

/// Why NVML could not be used. Every variant is a normal condition, not a bug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NvmlError {
    /// The library or a required symbol was not present on this host.
    Unavailable(String),
    /// The library was present but `nvmlInit_v2` failed (driver mismatch, no GPU).
    Init(String),
    /// A device-level query failed before any device could be read.
    Query(String),
}

impl fmt::Display for NvmlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NvmlError::Unavailable(why) => write!(f, "NVML unavailable: {why}"),
            NvmlError::Init(why) => write!(f, "NVML init failed: {why}"),
            NvmlError::Query(why) => write!(f, "NVML query failed: {why}"),
        }
    }
}

impl std::error::Error for NvmlError {}

/// One GPU reading from NVML. Fields stay `None` when the driver refuses them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NvmlGpu {
    pub index: u32,
    pub name: Option<String>,
    pub temperature_c: Option<f32>,
    pub power_watts: Option<f32>,
    pub power_limit_watts: Option<f32>,
    pub throttle_reasons: Vec<String>,
    pub thermally_throttled: bool,
    pub power_capped: bool,
}

/// Decode the `nvmlDeviceGetCurrentClocksThrottleReasons` bitmask.
///
/// Returns `(reasons, thermally_throttled, power_capped)`. `gpu_idle` and
/// `applications_clocks_setting` are reported but never count as a throttle:
/// an idle card is not hot, and an operator clock lock is not a fault.
pub fn decode_throttle_bits(bits: u64) -> (Vec<String>, bool, bool) {
    let mut reasons = Vec::new();
    let mut thermally = false;
    let mut power_capped = false;
    if bits & THROTTLE_SW_POWER_CAP != 0 {
        reasons.push("sw_power_cap".to_string());
        power_capped = true;
    }
    if bits & THROTTLE_HW_POWER_BRAKE != 0 {
        reasons.push("hw_power_brake_slowdown".to_string());
        power_capped = true;
    }
    if bits & THROTTLE_SW_THERMAL != 0 {
        reasons.push("sw_thermal_slowdown".to_string());
        thermally = true;
    }
    if bits & THROTTLE_HW_THERMAL != 0 {
        reasons.push("hw_thermal_slowdown".to_string());
        thermally = true;
    }
    if bits & THROTTLE_HW_SLOWDOWN != 0 {
        reasons.push("hw_slowdown".to_string());
        thermally = true;
    }
    if bits & THROTTLE_SYNC_BOOST != 0 {
        reasons.push("sync_boost".to_string());
    }
    if bits & THROTTLE_APPLICATIONS_CLOCKS != 0 {
        reasons.push("applications_clocks_setting".to_string());
    }
    if bits & THROTTLE_GPU_IDLE != 0 {
        reasons.push("gpu_idle".to_string());
    }
    (reasons, thermally, power_capped)
}

/// Decode the textual `clocks_throttle_reasons.active` cell from `nvidia-smi`,
/// e.g. `SW Power Cap` or `Not Active`. Accepts a hex mask too.
pub fn decode_throttle_text(text: &str) -> (Vec<String>, bool, bool) {
    let trimmed = text.trim().trim_matches(['[', ']']).trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("not active")
        || trimmed.eq_ignore_ascii_case("n/a")
    {
        return (Vec::new(), false, false);
    }
    if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X"))
        && let Ok(bits) = u64::from_str_radix(hex, 16)
    {
        return decode_throttle_bits(bits);
    }
    let mut reasons = Vec::new();
    let mut thermally = false;
    let mut power_capped = false;
    for part in trimmed.split([',', '|']) {
        let reason = part.trim();
        let lower = reason.to_ascii_lowercase();
        if lower.is_empty() || lower == "not active" {
            continue;
        }
        if lower.contains("power cap") || lower.contains("power brake") {
            power_capped = true;
        }
        if lower.contains("thermal") || lower.contains("hw slowdown") {
            thermally = true;
        }
        reasons.push(lower.replace(' ', "_"));
    }
    (reasons, thermally, power_capped)
}

/// Map one NVML reading onto the normalized [`GpuInfo`] shape. The caller
/// merges VRAM, utilization and fan from the `nvidia-smi` probe afterwards.
pub fn normalize_to_gpu_info(gpu: &NvmlGpu, index: u32) -> GpuInfo {
    GpuInfo {
        index,
        vendor: GpuVendor::Nvidia,
        name: gpu.name.clone(),
        temperature_c: gpu.temperature_c,
        power_watts: gpu.power_watts,
        power_limit_watts: gpu.power_limit_watts,
        thermally_throttled: gpu.thermally_throttled,
        power_capped: gpu.power_capped,
        throttle_reasons: gpu.throttle_reasons.clone(),
        thermal_source: Some("nvml".to_string()),
        memory_type: Some("discrete".to_string()),
        ..GpuInfo::default()
    }
}

type NvmlDevice = *mut c_void;

/// Resolved NVML entry points. `_lib` keeps the code mapped while the function
/// pointers are in use.
struct NvmlApi {
    _lib: Library,
    init: unsafe extern "C" fn() -> i32,
    shutdown: unsafe extern "C" fn() -> i32,
    device_count: unsafe extern "C" fn(*mut u32) -> i32,
    handle_by_index: unsafe extern "C" fn(u32, *mut NvmlDevice) -> i32,
    temperature: unsafe extern "C" fn(NvmlDevice, i32, *mut u32) -> i32,
    power_usage: unsafe extern "C" fn(NvmlDevice, *mut u32) -> i32,
    power_limit: unsafe extern "C" fn(NvmlDevice, *mut u32) -> i32,
    throttle_reasons: unsafe extern "C" fn(NvmlDevice, *mut u64) -> i32,
    device_name: unsafe extern "C" fn(NvmlDevice, *mut i8, u32) -> i32,
}

fn library_names() -> &'static [&'static str] {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        &["libnvidia-ml.so.1", "libnvidia-ml.so"]
    }
    #[cfg(target_os = "macos")]
    {
        &["libnvidia-ml.1.dylib", "libnvidia-ml.dylib"]
    }
    #[cfg(windows)]
    {
        &["nvml.dll"]
    }
    #[cfg(not(any(unix, windows)))]
    {
        &[]
    }
}

/// Copy one symbol out of the library. The caller supplies the NVML signature.
fn sym<T: Copy>(lib: &Library, names: &[&[u8]]) -> Option<T> {
    for name in names {
        // SAFETY: each `names` entry is an NVML export whose C signature the
        // caller encodes in `T`. The library outlives every function pointer
        // because `NvmlApi` stores it.
        if let Ok(symbol) = unsafe { lib.get::<T>(name) } {
            return Some(*symbol);
        }
    }
    None
}

impl NvmlApi {
    fn load() -> Result<Self, NvmlError> {
        let mut last_error = String::from("no NVML library name for this platform");
        for name in library_names() {
            // SAFETY: opening a vendor driver library by name. A failed open is
            // reported, never unwrapped.
            match unsafe { Library::new(*name) } {
                Ok(lib) => {
                    return match Self::from_library(lib) {
                        Some(api) => Ok(api),
                        None => Err(NvmlError::Unavailable(format!(
                            "{name} is present but does not export the required NVML symbols"
                        ))),
                    };
                }
                Err(err) => last_error = err.to_string(),
            }
        }
        Err(NvmlError::Unavailable(last_error))
    }

    fn from_library(lib: Library) -> Option<Self> {
        Some(Self {
            init: sym(&lib, &[b"nvmlInit_v2\0", b"nvmlInit\0"])?,
            shutdown: sym(&lib, &[b"nvmlShutdown\0"])?,
            device_count: sym(&lib, &[b"nvmlDeviceGetCount_v2\0", b"nvmlDeviceGetCount\0"])?,
            handle_by_index: sym(
                &lib,
                &[
                    b"nvmlDeviceGetHandleByIndex_v2\0",
                    b"nvmlDeviceGetHandleByIndex\0",
                ],
            )?,
            temperature: sym(&lib, &[b"nvmlDeviceGetTemperature\0"])?,
            power_usage: sym(&lib, &[b"nvmlDeviceGetPowerUsage\0"])?,
            power_limit: sym(&lib, &[b"nvmlDeviceGetEnforcedPowerLimit\0"])?,
            throttle_reasons: sym(&lib, &[b"nvmlDeviceGetCurrentClocksThrottleReasons\0"])?,
            device_name: sym(&lib, &[b"nvmlDeviceGetName\0"])?,
            _lib: lib,
        })
    }
}

/// Read every NVIDIA GPU through NVML.
///
/// `Err(NvmlError::Unavailable)` on a host without the library, `Err(Init)`
/// when the driver rejects initialisation. `Ok` may still be an empty list.
pub fn probe_nvml() -> Result<Vec<NvmlGpu>, NvmlError> {
    let api = NvmlApi::load()?;
    // SAFETY: `init` is `nvmlInit_v2` resolved from the NVML library.
    let rc = unsafe { (api.init)() };
    if rc != NVML_SUCCESS {
        return Err(NvmlError::Init(format!("nvmlInit_v2 returned {rc}")));
    }
    let devices = read_devices(&api);
    // SAFETY: paired with the successful `nvmlInit_v2` above.
    unsafe {
        (api.shutdown)();
    }
    devices
}

fn read_devices(api: &NvmlApi) -> Result<Vec<NvmlGpu>, NvmlError> {
    let mut count = 0u32;
    // SAFETY: `count` is a live `u32` owned by this frame.
    let rc = unsafe { (api.device_count)(&mut count) };
    if rc != NVML_SUCCESS {
        return Err(NvmlError::Query(format!(
            "nvmlDeviceGetCount_v2 returned {rc}"
        )));
    }
    let mut out = Vec::with_capacity(count as usize);
    for index in 0..count {
        let mut handle: NvmlDevice = std::ptr::null_mut();
        // SAFETY: `handle` is a live pointer written by NVML for `index`.
        let rc = unsafe { (api.handle_by_index)(index, &mut handle) };
        if rc != NVML_SUCCESS || handle.is_null() {
            continue;
        }
        out.push(read_device(api, index, handle));
    }
    Ok(out)
}

fn read_device(api: &NvmlApi, index: u32, handle: NvmlDevice) -> NvmlGpu {
    let mut gpu = NvmlGpu {
        index,
        ..NvmlGpu::default()
    };

    let mut temp = 0u32;
    // SAFETY: sensor 0 is the GPU die sensor; `temp` is a live `u32`.
    if unsafe { (api.temperature)(handle, NVML_TEMPERATURE_GPU, &mut temp) } == NVML_SUCCESS {
        gpu.temperature_c = Some(temp as f32);
    }

    let mut milliwatts = 0u32;
    // SAFETY: `milliwatts` is a live `u32`; NVML reports milliwatts.
    if unsafe { (api.power_usage)(handle, &mut milliwatts) } == NVML_SUCCESS {
        gpu.power_watts = Some(milliwatts as f32 / 1000.0);
    }
    let mut limit_milliwatts = 0u32;
    // SAFETY: same contract as `nvmlDeviceGetPowerUsage`.
    if unsafe { (api.power_limit)(handle, &mut limit_milliwatts) } == NVML_SUCCESS {
        gpu.power_limit_watts = Some(limit_milliwatts as f32 / 1000.0);
    }

    let mut bits = 0u64;
    // SAFETY: `bits` is a live `u64` that receives the throttle bitmask.
    if unsafe { (api.throttle_reasons)(handle, &mut bits) } == NVML_SUCCESS {
        let (reasons, thermally, capped) = decode_throttle_bits(bits);
        gpu.throttle_reasons = reasons;
        gpu.thermally_throttled = thermally;
        gpu.power_capped = capped;
    }

    let mut name = [0i8; NVML_DEVICE_NAME_BUFFER];
    // SAFETY: the buffer is `NVML_DEVICE_NAME_BUFFER` bytes, as NVML requires.
    if unsafe {
        (api.device_name)(
            handle,
            name.as_mut_ptr(),
            NVML_DEVICE_NAME_BUFFER as u32,
        )
    } == NVML_SUCCESS
    {
        // SAFETY: NVML NUL-terminates the buffer it just filled.
        let text = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }
            .to_string_lossy()
            .trim()
            .to_string();
        if !text.is_empty() {
            gpu.name = Some(text);
        }
    }

    gpu
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_cap_bit_is_a_power_flag_and_not_thermal() {
        let (reasons, thermally, capped) = decode_throttle_bits(THROTTLE_SW_POWER_CAP);
        assert_eq!(reasons, vec!["sw_power_cap"]);
        assert!(capped);
        assert!(!thermally);
    }

    #[test]
    fn thermal_bits_are_thermal_flags() {
        let (reasons, thermally, capped) = decode_throttle_bits(
            THROTTLE_SW_THERMAL | THROTTLE_HW_THERMAL | THROTTLE_HW_SLOWDOWN,
        );
        assert!(thermally);
        assert!(!capped);
        assert_eq!(
            reasons,
            vec![
                "sw_thermal_slowdown",
                "hw_thermal_slowdown",
                "hw_slowdown"
            ]
        );
    }

    #[test]
    fn idle_and_clock_locks_are_reported_but_never_count_as_a_throttle() {
        let (reasons, thermally, capped) =
            decode_throttle_bits(THROTTLE_GPU_IDLE | THROTTLE_APPLICATIONS_CLOCKS);
        assert!(!thermally);
        assert!(!capped);
        assert_eq!(
            reasons,
            vec!["applications_clocks_setting", "gpu_idle"]
        );
    }

    #[test]
    fn no_bits_means_no_throttle() {
        let (reasons, thermally, capped) = decode_throttle_bits(0);
        assert!(reasons.is_empty());
        assert!(!thermally);
        assert!(!capped);
    }

    #[test]
    fn textual_cells_map_to_the_same_flags() {
        assert_eq!(decode_throttle_text("Not Active"), (Vec::new(), false, false));
        assert_eq!(decode_throttle_text(""), (Vec::new(), false, false));
        let (_, thermally, capped) = decode_throttle_text("SW Power Cap");
        assert!(capped);
        assert!(!thermally);
        let (reasons, thermally, capped) = decode_throttle_text("HW Thermal Slowdown");
        assert!(thermally);
        assert!(!capped);
        assert_eq!(reasons, vec!["hw_thermal_slowdown"]);
        let (_, thermally, _) = decode_throttle_text("0x40");
        assert!(thermally);
        let (_, _, capped) = decode_throttle_text("0x0000000000000004");
        assert!(capped);
    }

    #[test]
    fn normalize_maps_every_field_and_marks_the_source() {
        let gpu = NvmlGpu {
            index: 0,
            name: Some("NVIDIA GeForce RTX 3050".into()),
            temperature_c: Some(71.0),
            power_watts: Some(88.5),
            power_limit_watts: Some(130.0),
            throttle_reasons: vec!["sw_power_cap".into()],
            thermally_throttled: false,
            power_capped: true,
        };
        let info = normalize_to_gpu_info(&gpu, 3);
        assert_eq!(info.index, 3);
        assert_eq!(info.vendor, GpuVendor::Nvidia);
        assert_eq!(info.temperature_c, Some(71.0));
        assert_eq!(info.power_watts, Some(88.5));
        assert_eq!(info.power_limit_watts, Some(130.0));
        assert!(info.power_capped);
        assert_eq!(info.throttle_reasons, vec!["sw_power_cap"]);
        assert_eq!(info.vram_total_bytes, None);
        assert_eq!(info.thermal_source.as_deref(), Some("nvml"));
    }

    #[test]
    fn a_host_without_nvml_reports_an_error_instead_of_panicking() {
        // Either the driver is present (Ok) or it is not (Err). Both are fine;
        // the contract is that this call never panics.
        match probe_nvml() {
            Ok(gpus) => {
                for gpu in gpus {
                    assert!(gpu.temperature_c.is_none_or(|t| t > 0.0));
                }
            }
            Err(err) => {
                assert!(!err.to_string().is_empty());
            }
        }
    }
}
