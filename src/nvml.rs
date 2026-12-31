use anyhow::{Context, Result, anyhow};
use libloading::{Library, Symbol};
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::mem::size_of;
use std::path::Path;

const NVML_SUCCESS: c_int = 0;
const NVML_ERROR_NOT_SUPPORTED: c_int = 3;
const NVML_ERROR_NO_PERMISSION: c_int = 4;

const NVML_TEMPERATURE_GPU: c_uint = 0;
const NVML_CLOCK_GRAPHICS: c_uint = 0;
const NVML_CLOCK_MEM: c_uint = 2;
const NVML_PSTATE_0: c_uint = 0;

// NVML clocks event / throttle reason bitmask flags
pub const NVML_CLOCKS_EVENT_REASON_GPU_IDLE: u64 = 0x0000_0000_0000_0001;
pub const NVML_CLOCKS_EVENT_REASON_APPLICATIONS_CLOCKS_SETTING: u64 = 0x0000_0000_0000_0002;
pub const NVML_CLOCKS_EVENT_REASON_SW_POWER_CAP: u64 = 0x0000_0000_0000_0004;
pub const NVML_CLOCKS_EVENT_REASON_HW_SLOWDOWN: u64 = 0x0000_0000_0000_0008;
pub const NVML_CLOCKS_EVENT_REASON_SYNC_BOOST: u64 = 0x0000_0000_0000_0010;
pub const NVML_CLOCKS_EVENT_REASON_SW_THERMAL_SLOWDOWN: u64 = 0x0000_0000_0000_0020;
pub const NVML_CLOCKS_EVENT_REASON_HW_THERMAL_SLOWDOWN: u64 = 0x0000_0000_0000_0040;
pub const NVML_CLOCKS_EVENT_REASON_HW_POWER_BRAKE_SLOWDOWN: u64 = 0x0000_0000_0000_0080;
pub const NVML_CLOCKS_EVENT_REASON_BOARD_LIMIT: u64 = 0x0000_0000_0000_0200;
pub const NVML_CLOCKS_EVENT_REASON_RELIABILITY: u64 = 0x0000_0000_0000_0400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerfCapSeverity {
    Neutral,
    Good,
    Info,
    Warn,
    Danger,
}

#[derive(Debug, Clone)]
pub struct PerfCapInfo {
    pub short_label: &'static str,
    pub title: &'static str,
    pub explanation: String,
    pub severity: PerfCapSeverity,
}

/// Interprets NVML's clock event / throttle reason bitmask together with live wattage vs
/// power limit into a clear, user-friendly status and tuning explanation.
pub fn interpret_perf_cap(
    reasons: u64,
    gpu_util_pct: u32,
    core_clock_mhz: u32,
    max_core_clock_mhz: u32,
    power_draw_w: f32,
    power_limit_w: u32,
    power_limit_max_w: u32,
) -> PerfCapInfo {
    let hw_power_brake = (reasons & NVML_CLOCKS_EVENT_REASON_HW_POWER_BRAKE_SLOWDOWN) != 0;
    let hw_thermal = (reasons & NVML_CLOCKS_EVENT_REASON_HW_THERMAL_SLOWDOWN) != 0;
    let sw_thermal = (reasons & NVML_CLOCKS_EVENT_REASON_SW_THERMAL_SLOWDOWN) != 0;
    let sw_power = (reasons & NVML_CLOCKS_EVENT_REASON_SW_POWER_CAP) != 0;
    let board_limit = (reasons & NVML_CLOCKS_EVENT_REASON_BOARD_LIMIT) != 0;
    let reliability = (reasons & NVML_CLOCKS_EVENT_REASON_RELIABILITY) != 0;
    let app_clocks = (reasons & NVML_CLOCKS_EVENT_REASON_APPLICATIONS_CLOCKS_SETTING) != 0;
    let sync_boost = (reasons & NVML_CLOCKS_EVENT_REASON_SYNC_BOOST) != 0;
    let gpu_idle = (reasons & NVML_CLOCKS_EVENT_REASON_GPU_IDLE) != 0;
    let hw_slowdown = (reasons & NVML_CLOCKS_EVENT_REASON_HW_SLOWDOWN) != 0;

    // On modern RTX / Blackwell drivers, NVML's SW_POWER_CAP bit often only pulses during the
    // initial clamp and then clears once the GPU settles right at the Watt ceiling (e.g. 149.9 / 150 W).
    // Treat sustained draw >= 96% of the configured power limit under load as Power Limited.
    let at_power_limit = power_limit_w > 0
        && gpu_util_pct >= 50
        && power_draw_w >= (power_limit_w as f32) * 0.96;
    let power_limited = sw_power || at_power_limit;

    // Also recognize when our own Max Clock Cap is actively ceiling the GPU under load
    let near_clock_cap = max_core_clock_mhz > 0
        && gpu_util_pct >= 50
        && core_clock_mhz.saturating_add(30) >= max_core_clock_mhz;
    let clock_cap_active = app_clocks || near_clock_cap;

    let mut secondary: Vec<&'static str> = Vec::new();
    let (short_label, title, base_explanation, severity) = if hw_power_brake {
        if hw_thermal || sw_thermal {
            secondary.push("Thermal");
        }
        if power_limited {
            secondary.push("Power Limit");
        }
        (
            "PWR-BRK",
            "Hardware Power Brake",
            "External power-brake protection is throttling the GPU (PSU droop or power delivery alert). Check GPU power cables and PSU capacity.".to_string(),
            PerfCapSeverity::Danger,
        )
    } else if hw_thermal {
        if power_limited {
            secondary.push("Power Limit");
        }
        (
            "THRM!",
            "Hardware Thermal Slowdown",
            "GPU hit its critical hardware temperature limit and is aggressively reducing clocks. Raise fan speeds, improve airflow, or reduce power/voltage.".to_string(),
            PerfCapSeverity::Danger,
        )
    } else if sw_thermal {
        if power_limited {
            secondary.push("Power Limit");
        }
        if clock_cap_active {
            secondary.push("Max Clock Cap");
        }
        (
            "THRM",
            "Thermal Limit",
            "Boost is limited by GPU temperature. Use a more aggressive firmware fan curve, improve airflow, or undervolt to lower temperatures.".to_string(),
            PerfCapSeverity::Danger,
        )
    } else if power_limited {
        if board_limit {
            secondary.push("Board Limit");
        }
        if clock_cap_active {
            secondary.push("Max Clock Cap");
        }
        let at_max_pl = power_limit_max_w > 0 && power_limit_w >= power_limit_max_w;
        let advice = if at_max_pl {
            "Power Limit is already at its hardware maximum — undervolt (+Core Offset + Max Clock Cap) to hold higher clocks within the same watt budget."
        } else {
            "Raise Power Limit for more boost headroom, or undervolt (+Core Offset + Max Clock Cap) to hold higher clocks within the same watt budget."
        };
        let detail = if power_limit_w > 0 {
            let pct = ((power_draw_w / power_limit_w as f32) * 100.0).round() as u32;
            format!(
                "GPU is capped by its Power Limit ({:.0} / {} W · {}%). {advice}",
                power_draw_w, power_limit_w, pct
            )
        } else {
            format!("GPU is hitting its configured Power Limit (W). {advice}")
        };
        ("PWR", "Power Limit", detail, PerfCapSeverity::Warn)
    } else if board_limit {
        (
            "PWR-BRD",
            "Board Power / Current Limit",
            "GPU hit its VRM/board power or current limit. Lowering voltage (undervolting) reduces current draw and can regain boost clocks.".to_string(),
            PerfCapSeverity::Warn,
        )
    } else if hw_slowdown {
        (
            "HW-LIM",
            "Hardware Slowdown",
            "A hardware protection limit is reducing GPU clocks (power, thermal, or voltage protection).".to_string(),
            PerfCapSeverity::Danger,
        )
    } else if clock_cap_active {
        (
            "CLK CAP",
            "Max Clock Cap",
            "Boost is cleanly bounded by your Max Clock Cap ceiling with power and thermal headroom to spare — the ideal steady state for a flat-top undervolt.".to_string(),
            PerfCapSeverity::Info,
        )
    } else if sync_boost {
        (
            "SYNC",
            "Sync Boost",
            "Clocks are synchronized with another GPU via Sync Boost.".to_string(),
            PerfCapSeverity::Neutral,
        )
    } else if gpu_idle || gpu_util_pct < 20 {
        (
            "IDLE",
            "Idle / Low Load",
            "GPU is idle or under light desktop load. Clocks scale down automatically to save power until a 3D workload starts.".to_string(),
            PerfCapSeverity::Neutral,
        )
    } else if reliability || gpu_util_pct >= 75 {
        (
            "V-CEIL",
            "Voltage Ceiling (Healthy)",
            "GPU has power and thermal headroom and is riding its normal V/F reliability voltage ceiling. Raising Power Limit won't boost further — use +Core Offset to push clocks higher.".to_string(),
            PerfCapSeverity::Good,
        )
    } else {
        (
            "UTIL",
            "Utilization Limited",
            "GPU is not fully saturated (likely CPU-bound, FPS-capped, or a light scene). No power or thermal throttle is active.".to_string(),
            PerfCapSeverity::Neutral,
        )
    };

    let explanation = if secondary.is_empty() {
        base_explanation
    } else {
        format!("{base_explanation} Also active: {}.", secondary.join(", "))
    };

    PerfCapInfo {
        short_label,
        title,
        explanation,
        severity,
    }
}

#[repr(C)]
#[derive(Default, Debug, Clone, Copy)]
struct NvmlUtilization {
    gpu: c_uint,
    memory: c_uint,
}

#[repr(C)]
#[derive(Default, Debug, Clone, Copy)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

#[repr(C)]
#[derive(Default, Debug, Clone, Copy)]
struct NvmlClockOffset {
    version: c_uint,
    clock_type: c_uint,
    pstate: c_uint,
    clock_offset_mhz: c_int,
    min_clock_offset_mhz: c_int,
    max_clock_offset_mhz: c_int,
}

impl NvmlClockOffset {
    fn new(clock_type: c_uint) -> Self {
        Self {
            version: (size_of::<Self>() as c_uint) | (1 << 24),
            clock_type,
            pstate: NVML_PSTATE_0,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClockOffsetInfo {
    pub current_mhz: i32,
    pub min_mhz: i32,
    pub max_mhz: i32,
}

#[derive(Debug, Clone)]
pub struct PowerLimitInfo {
    pub current_w: u32,
    pub default_w: u32,
    pub min_w: u32,
    pub max_w: u32,
}

#[derive(Debug, Clone)]
pub struct GpuTelemetry {
    pub name: String,
    pub driver_version: String,
    pub temp_c: u32,
    pub gpu_util_pct: u32,
    pub mem_util_pct: u32,
    pub core_clock_mhz: u32,
    pub mem_clock_mhz: u32,
    pub vram_used_mb: u64,
    pub vram_total_mb: u64,
    pub power_draw_w: f32,
    pub power_limit: PowerLimitInfo,
    pub core_offset: ClockOffsetInfo,
    pub mem_offset: ClockOffsetInfo,
    pub perf_cap_reasons: u64,
}

pub struct Nvml {
    lib: Library,
    device: *mut c_void,
}

// Safety: NVML device handles are process-global opaque pointers safe to use across threads
// when serialized by our Mutex.
unsafe impl Send for Nvml {}

impl Nvml {
    pub fn open(gpu_index: u32) -> Result<Self> {
        let candidates = [
            r"C:\Windows\System32\nvml.dll",
            r"C:\Program Files\NVIDIA Corporation\NVSMI\nvml.dll",
            "nvml.dll",
        ];

        let mut lib = None;
        for path in candidates {
            if path == "nvml.dll" || Path::new(path).exists() {
                if let Ok(loaded) = unsafe { Library::new(path) } {
                    lib = Some(loaded);
                    break;
                }
            }
        }
        let lib = lib.ok_or_else(|| anyhow!("Failed to load nvml.dll — is the NVIDIA driver installed?"))?;

        unsafe {
            let init: Symbol<unsafe extern "C" fn() -> c_int> =
                lib.get(b"nvmlInit_v2\0").context("missing nvmlInit_v2")?;
            check_nvml("nvmlInit_v2", init())?;

            let get_handle: Symbol<unsafe extern "C" fn(c_uint, *mut *mut c_void) -> c_int> = lib
                .get(b"nvmlDeviceGetHandleByIndex_v2\0")
                .context("missing nvmlDeviceGetHandleByIndex_v2")?;
            let mut device: *mut c_void = std::ptr::null_mut();
            check_nvml("nvmlDeviceGetHandleByIndex_v2", get_handle(gpu_index, &mut device))?;

            Ok(Self { lib, device })
        }
    }

    pub fn read_telemetry(&self) -> Result<GpuTelemetry> {
        unsafe {
            let name = self.get_name().unwrap_or_else(|_| "NVIDIA GPU".to_string());
            let driver_version = self
                .get_driver_version()
                .unwrap_or_else(|_| "unknown".to_string());

            let temp_c = self.get_temperature().unwrap_or(0);
            let (gpu_util_pct, mem_util_pct) = self.get_utilization().unwrap_or((0, 0));
            let core_clock_mhz = self.get_clock(NVML_CLOCK_GRAPHICS).unwrap_or(0);
            let mem_clock_mhz = self.get_clock(NVML_CLOCK_MEM).unwrap_or(0);
            let (vram_used_mb, vram_total_mb) = self.get_memory_info().unwrap_or((0, 0));
            let power_draw_w = self.get_power_usage_mw().unwrap_or(0) as f32 / 1000.0;
            let power_limit = self.get_power_limit().unwrap_or(PowerLimitInfo {
                current_w: 0,
                default_w: 0,
                min_w: 0,
                max_w: 0,
            });
            let core_offset = self
                .get_clock_offset(NVML_CLOCK_GRAPHICS)
                .unwrap_or(ClockOffsetInfo {
                    current_mhz: 0,
                    min_mhz: -1000,
                    max_mhz: 1000,
                });
            let mem_offset = self
                .get_clock_offset(NVML_CLOCK_MEM)
                .unwrap_or(ClockOffsetInfo {
                    current_mhz: 0,
                    min_mhz: -2000,
                    max_mhz: 6000,
                });
            let perf_cap_reasons = self.get_clocks_event_reasons().unwrap_or(0);

            Ok(GpuTelemetry {
                name,
                driver_version,
                temp_c,
                gpu_util_pct,
                mem_util_pct,
                core_clock_mhz,
                mem_clock_mhz,
                vram_used_mb,
                vram_total_mb,
                power_draw_w,
                power_limit,
                core_offset,
                mem_offset,
                perf_cap_reasons,
            })
        }
    }

    pub fn set_core_offset(&self, offset_mhz: i32) -> Result<()> {
        unsafe { self.set_clock_offset(NVML_CLOCK_GRAPHICS, offset_mhz) }
    }

    pub fn set_mem_offset(&self, offset_mhz: i32) -> Result<()> {
        // NVML MEM clock offset operates in 2x MCLK (effective) units on modern GDDR6X/GDDR7 GPUs,
        // while nvmlDeviceGetClockInfo(MEM) and standard tuning tools report 1x MCLK.
        unsafe { self.set_clock_offset(NVML_CLOCK_MEM, offset_mhz.saturating_mul(2)) }
    }

    pub fn set_power_limit_w(&self, watts: u32) -> Result<()> {
        unsafe {
            let f: Symbol<unsafe extern "C" fn(*mut c_void, c_uint) -> c_int> = self
                .lib
                .get(b"nvmlDeviceSetPowerManagementLimit\0")
                .context("missing nvmlDeviceSetPowerManagementLimit")?;
            check_nvml("nvmlDeviceSetPowerManagementLimit", f(self.device, watts * 1000))
        }
    }

    /// Caps maximum core boost clock (MHz) for V/F curve flattening / undervolting.
    /// Pass `0` to unlock back to full VBIOS boost range.
    pub fn set_max_core_clock(&self, max_mhz: u32) -> Result<()> {
        unsafe {
            if max_mhz == 0 {
                let f: Symbol<unsafe extern "C" fn(*mut c_void) -> c_int> = self
                    .lib
                    .get(b"nvmlDeviceResetGpuLockedClocks\0")
                    .context("missing nvmlDeviceResetGpuLockedClocks")?;
                check_nvml("nvmlDeviceResetGpuLockedClocks", f(self.device))
            } else {
                let f: Symbol<unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_int> = self
                    .lib
                    .get(b"nvmlDeviceSetGpuLockedClocks\0")
                    .context("missing nvmlDeviceSetGpuLockedClocks")?;
                check_nvml("nvmlDeviceSetGpuLockedClocks", f(self.device, 0, max_mhz))
            }
        }
    }

    unsafe fn get_name(&self) -> Result<String> {
        let f: Symbol<unsafe extern "C" fn(*mut c_void, *mut c_char, c_uint) -> c_int> =
            unsafe { self.lib.get(b"nvmlDeviceGetName\0")? };
        let mut buf = [0u8; 96];
        check_nvml("nvmlDeviceGetName", unsafe {
            f(self.device, buf.as_mut_ptr() as *mut c_char, buf.len() as c_uint)
        })?;
        Ok(unsafe { CStr::from_ptr(buf.as_ptr() as *const c_char) }
            .to_string_lossy()
            .into_owned())
    }

    unsafe fn get_driver_version(&self) -> Result<String> {
        let f: Symbol<unsafe extern "C" fn(*mut c_char, c_uint) -> c_int> =
            unsafe { self.lib.get(b"nvmlSystemGetDriverVersion\0")? };
        let mut buf = [0u8; 80];
        check_nvml("nvmlSystemGetDriverVersion", unsafe {
            f(buf.as_mut_ptr() as *mut c_char, buf.len() as c_uint)
        })?;
        Ok(unsafe { CStr::from_ptr(buf.as_ptr() as *const c_char) }
            .to_string_lossy()
            .into_owned())
    }

    unsafe fn get_temperature(&self) -> Result<u32> {
        let f: Symbol<unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int> =
            unsafe { self.lib.get(b"nvmlDeviceGetTemperature\0")? };
        let mut temp: c_uint = 0;
        check_nvml("nvmlDeviceGetTemperature", unsafe {
            f(self.device, NVML_TEMPERATURE_GPU, &mut temp)
        })?;
        Ok(temp)
    }

    unsafe fn get_utilization(&self) -> Result<(u32, u32)> {
        let f: Symbol<unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> c_int> =
            unsafe { self.lib.get(b"nvmlDeviceGetUtilizationRates\0")? };
        let mut u = NvmlUtilization::default();
        check_nvml("nvmlDeviceGetUtilizationRates", unsafe { f(self.device, &mut u) })?;
        Ok((u.gpu, u.memory))
    }

    unsafe fn get_clock(&self, clock_type: c_uint) -> Result<u32> {
        let f: Symbol<unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int> =
            unsafe { self.lib.get(b"nvmlDeviceGetClockInfo\0")? };
        let mut mhz: c_uint = 0;
        check_nvml("nvmlDeviceGetClockInfo", unsafe {
            f(self.device, clock_type, &mut mhz)
        })?;
        Ok(mhz)
    }

    unsafe fn get_memory_info(&self) -> Result<(u64, u64)> {
        let f: Symbol<unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> c_int> =
            unsafe { self.lib.get(b"nvmlDeviceGetMemoryInfo\0")? };
        let mut mem = NvmlMemory::default();
        check_nvml("nvmlDeviceGetMemoryInfo", unsafe {
            f(self.device, &mut mem)
        })?;
        Ok((mem.used / (1024 * 1024), mem.total / (1024 * 1024)))
    }

    unsafe fn get_power_usage_mw(&self) -> Result<u32> {
        let f: Symbol<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int> =
            unsafe { self.lib.get(b"nvmlDeviceGetPowerUsage\0")? };
        let mut mw: c_uint = 0;
        check_nvml("nvmlDeviceGetPowerUsage", unsafe { f(self.device, &mut mw) })?;
        Ok(mw)
    }

    unsafe fn get_power_limit(&self) -> Result<PowerLimitInfo> {
        let f_cur: Symbol<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int> =
            unsafe { self.lib.get(b"nvmlDeviceGetPowerManagementLimit\0")? };
        let f_def: Symbol<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int> =
            unsafe { self.lib.get(b"nvmlDeviceGetPowerManagementDefaultLimit\0")? };
        let f_con: Symbol<unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut c_uint) -> c_int> =
            unsafe { self.lib.get(b"nvmlDeviceGetPowerManagementLimitConstraints\0")? };

        let (mut cur, mut def, mut min_mw, mut max_mw) = (0u32, 0u32, 0u32, 0u32);
        check_nvml("GetPowerManagementLimit", unsafe { f_cur(self.device, &mut cur) })?;
        let _ = unsafe { f_def(self.device, &mut def) };
        let _ = unsafe { f_con(self.device, &mut min_mw, &mut max_mw) };

        Ok(PowerLimitInfo {
            current_w: cur / 1000,
            default_w: def / 1000,
            min_w: min_mw / 1000,
            max_w: max_mw / 1000,
        })
    }

    unsafe fn get_clock_offset(&self, clock_type: c_uint) -> Result<ClockOffsetInfo> {
        let f: Symbol<unsafe extern "C" fn(*mut c_void, *mut NvmlClockOffset) -> c_int> =
            unsafe { self.lib.get(b"nvmlDeviceGetClockOffsets\0")? };
        let mut info = NvmlClockOffset::new(clock_type);
        check_nvml("nvmlDeviceGetClockOffsets", unsafe {
            f(self.device, &mut info)
        })?;
        let div = if clock_type == NVML_CLOCK_MEM { 2 } else { 1 };
        Ok(ClockOffsetInfo {
            current_mhz: info.clock_offset_mhz / div,
            min_mhz: info.min_clock_offset_mhz / div,
            max_mhz: info.max_clock_offset_mhz / div,
        })
    }

    unsafe fn get_clocks_event_reasons(&self) -> Result<u64> {
        let mut reasons: u64 = 0;
        if let Ok(f) = unsafe {
            self.lib
                .get::<unsafe extern "C" fn(*mut c_void, *mut u64) -> c_int>(
                    b"nvmlDeviceGetCurrentClocksEventReasons\0",
                )
        } {
            if unsafe { f(self.device, &mut reasons) } == NVML_SUCCESS {
                return Ok(reasons);
            }
        }
        let f: Symbol<unsafe extern "C" fn(*mut c_void, *mut u64) -> c_int> = unsafe {
            self.lib
                .get(b"nvmlDeviceGetCurrentClocksThrottleReasons\0")?
        };
        check_nvml("nvmlDeviceGetCurrentClocksThrottleReasons", unsafe {
            f(self.device, &mut reasons)
        })?;
        Ok(reasons)
    }

    unsafe fn set_clock_offset(&self, clock_type: c_uint, offset_mhz: i32) -> Result<()> {
        let f: Symbol<unsafe extern "C" fn(*mut c_void, *mut NvmlClockOffset) -> c_int> =
            unsafe { self.lib.get(b"nvmlDeviceSetClockOffsets\0")? };
        let mut info = NvmlClockOffset::new(clock_type);
        info.clock_offset_mhz = offset_mhz;
        check_nvml("nvmlDeviceSetClockOffsets", unsafe {
            f(self.device, &mut info)
        })
    }
}

impl Drop for Nvml {
    fn drop(&mut self) {
        unsafe {
            if let Ok(shutdown) = self
                .lib
                .get::<unsafe extern "C" fn() -> c_int>(b"nvmlShutdown\0")
            {
                let _ = shutdown();
            }
        }
    }
}

fn check_nvml(op: &str, code: c_int) -> Result<()> {
    match code {
        NVML_SUCCESS => Ok(()),
        NVML_ERROR_NO_PERMISSION => Err(anyhow!(
            "{op}: permission denied (run as Administrator to modify GPU clocks/power)"
        )),
        NVML_ERROR_NOT_SUPPORTED => Err(anyhow!("{op}: not supported on this GPU/driver")),
        other => Err(anyhow!("{op}: NVML error code {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perf_cap_prioritizes_thermal_over_power_and_notes_secondary() {
        let info = interpret_perf_cap(
            NVML_CLOCKS_EVENT_REASON_SW_THERMAL_SLOWDOWN | NVML_CLOCKS_EVENT_REASON_SW_POWER_CAP,
            99,
            2400,
            0,
            180.0,
            180,
            200,
        );
        assert_eq!(info.short_label, "THRM");
        assert_eq!(info.severity, PerfCapSeverity::Danger);
        assert!(info.explanation.contains("Power Limit"));
    }

    #[test]
    fn perf_cap_detects_sustained_power_limit_even_when_nvml_reports_reliability() {
        // Matches real RTX 5060 Ti behavior: settled at 149.95 W / 150 W while NVML reports 0x400
        let info = interpret_perf_cap(
            NVML_CLOCKS_EVENT_REASON_RELIABILITY,
            99,
            2650,
            0,
            149.95,
            150,
            180,
        );
        assert_eq!(info.short_label, "PWR");
        assert_eq!(info.severity, PerfCapSeverity::Warn);
        assert!(info.explanation.contains("150 / 150 W"));
        assert!(info.explanation.contains("Raise Power Limit"));
    }

    #[test]
    fn perf_cap_power_limit_at_max_omits_raise_power_limit_advice() {
        let info = interpret_perf_cap(
            NVML_CLOCKS_EVENT_REASON_SW_POWER_CAP,
            99,
            2700,
            0,
            180.0,
            180,
            180,
        );
        assert_eq!(info.short_label, "PWR");
        assert!(!info.explanation.contains("Raise Power Limit"));
        assert!(info.explanation.contains("hardware maximum"));
    }

    #[test]
    fn perf_cap_identifies_voltage_ceiling_when_loaded_with_power_headroom() {
        let info =
            interpret_perf_cap(NVML_CLOCKS_EVENT_REASON_RELIABILITY, 96, 2750, 0, 125.0, 180, 180);
        assert_eq!(info.short_label, "V-CEIL");
        assert_eq!(info.severity, PerfCapSeverity::Good);
    }

    #[test]
    fn perf_cap_identifies_clock_cap_when_undervolt_cap_is_active() {
        let info = interpret_perf_cap(0, 92, 2685, 2700, 130.0, 180, 180);
        assert_eq!(info.short_label, "CLK CAP");
        assert_eq!(info.severity, PerfCapSeverity::Info);
    }

    #[test]
    fn perf_cap_identifies_idle_and_util_limited() {
        let idle = interpret_perf_cap(NVML_CLOCKS_EVENT_REASON_GPU_IDLE, 4, 210, 0, 12.0, 180, 180);
        assert_eq!(idle.short_label, "IDLE");
        let util = interpret_perf_cap(0, 48, 2100, 0, 75.0, 180, 180);
        assert_eq!(util.short_label, "UTIL");
    }
}
