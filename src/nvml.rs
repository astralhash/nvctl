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
