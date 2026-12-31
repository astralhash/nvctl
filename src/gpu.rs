use crate::nvapi::{FanCurvePoint, FanFirmwareLimits, FanMode, FanStatus, LowLatencyMode, NvApi};
use crate::nvml::{GpuTelemetry, Nvml};
use anyhow::Result;

#[derive(Debug, Clone)]
pub struct GpuSnapshot {
    pub telemetry: GpuTelemetry,
    pub core_voltage_mv: u32,
    pub voltage_boost_pct: u32,
    pub fans: Vec<FanStatus>,
    pub fan_limits: FanFirmwareLimits,
    pub firmware_curve: Option<[FanCurvePoint; 3]>,
    pub fps_limit: u32,
    pub low_latency: LowLatencyMode,
    pub is_admin: bool,
}

#[derive(Debug, Clone)]
pub struct LiveTelemetry {
    pub telemetry: GpuTelemetry,
    pub core_voltage_mv: u32,
    pub fans: Vec<FanStatus>,
}

pub struct GpuController {
    gpu_index: u32,
    nvml: Nvml,
    nvapi: NvApi,
    is_admin: bool,
}

impl GpuController {
    pub fn open(gpu_index: u32) -> Result<Self> {
        let nvml = Nvml::open(gpu_index)?;
        let nvapi = NvApi::open(gpu_index as usize)?;
        let is_admin = is_admin();
        Ok(Self {
            gpu_index,
            nvml,
            nvapi,
            is_admin,
        })
    }

    pub fn gpu_index(&self) -> u32 {
        self.gpu_index
    }

    /// Fast snapshot (~1.5 ms) that skips slow NVIDIA DRS database loads (`DRS_LoadSettings`).
    /// `fps_limit` and `low_latency` default to `0` / `Off` and can be populated separately.
    pub fn snapshot_fast(&self) -> Result<GpuSnapshot> {
        let telemetry = self.nvml.read_telemetry()?;
        let core_voltage_mv = self.nvapi.read_core_voltage_mv().unwrap_or(0);
        let voltage_boost_pct = self.nvapi.read_core_voltage_boost_pct().unwrap_or(0);
        let fans = self.nvapi.read_fans().unwrap_or_default();
        let fan_limits = FanFirmwareLimits::from_fans(&fans);
        let firmware_curve = self.nvapi.read_firmware_fan_curve().ok();
        Ok(GpuSnapshot {
            telemetry,
            core_voltage_mv,
            voltage_boost_pct,
            fans,
            fan_limits,
            firmware_curve,
            fps_limit: 0,
            low_latency: LowLatencyMode::Off,
            is_admin: self.is_admin,
        })
    }

    pub fn snapshot(&self) -> Result<GpuSnapshot> {
        let mut snap = self.snapshot_fast()?;
        if let Ok((fps_limit, low_latency)) = self.nvapi.read_fps_and_low_latency() {
            snap.fps_limit = fps_limit;
            snap.low_latency = low_latency;
        }
        Ok(snap)
    }

    pub fn read_fps_and_low_latency(&self) -> Result<(u32, LowLatencyMode)> {
        self.nvapi.read_fps_and_low_latency()
    }

    /// Fast live-telemetry poll for the 1 Hz UI loop.
    /// Avoids slow DRS database loads (`DRS_LoadSettings`) and static firmware queries.
    pub fn poll_live(&self) -> Result<LiveTelemetry> {
        let telemetry = self.nvml.read_telemetry()?;
        let core_voltage_mv = self.nvapi.read_core_voltage_mv().unwrap_or(0);
        let fans = self.nvapi.read_fans().unwrap_or_default();
        Ok(LiveTelemetry {
            telemetry,
            core_voltage_mv,
            fans,
        })
    }

    pub fn set_core_offset(&self, mhz: i32) -> Result<()> {
        self.nvml.set_core_offset(mhz)
    }

    pub fn set_mem_offset(&self, mhz: i32) -> Result<()> {
        self.nvml.set_mem_offset(mhz)
    }

    pub fn set_power_limit_w(&self, watts: u32) -> Result<()> {
        self.nvml.set_power_limit_w(watts)
    }

    pub fn set_core_voltage_boost_pct(&self, pct: u32) -> Result<()> {
        self.nvapi.set_core_voltage_boost_pct(pct)
    }

    pub fn set_max_core_clock(&self, max_mhz: u32) -> Result<()> {
        self.nvml.set_max_core_clock(max_mhz)
    }

    pub fn set_fans_auto(&self) -> Result<()> {
        self.nvapi.set_fans_auto()
    }

    pub fn set_fans_manual(&self, pct: u32) -> Result<()> {
        self.nvapi.set_fans_manual(pct)
    }

    pub fn set_firmware_fan_curve(&self, pts: [FanCurvePoint; 3]) -> Result<()> {
        self.nvapi.set_firmware_fan_curve(pts)
    }

    pub fn set_fps_limit(&self, fps: u32) -> Result<()> {
        self.nvapi.set_fps_limit(fps)
    }

    pub fn set_low_latency_mode(&self, mode: LowLatencyMode) -> Result<()> {
        self.nvapi.set_low_latency_mode(mode)
    }

    pub fn set_fps_and_low_latency(&self, fps: u32, mode: LowLatencyMode) -> Result<()> {
        self.nvapi.set_fps_and_low_latency(fps, mode)
    }

    pub fn active_fan_mode(fans: &[FanStatus]) -> FanMode {
        if fans.iter().any(|f| f.mode == FanMode::Manual) {
            FanMode::Manual
        } else {
            FanMode::Auto
        }
    }
}

/// Lightweight Windows elevation check without pulling in extra Win32 crates:
/// opening the PhysicalDrive0 or querying `net session` isn't ideal; instead we call
/// `advapi32!OpenProcessToken` + `GetTokenInformation(TokenElevation)` via libloading.
pub fn is_admin() -> bool {
    use libloading::Library;
    use std::ffi::c_void;

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_ELEVATION: u32 = 20;

    unsafe {
        let Ok(k32) = Library::new("kernel32.dll") else {
            return false;
        };
        let Ok(adv) = Library::new("advapi32.dll") else {
            return false;
        };

        let Ok(get_cur_proc) = k32.get::<unsafe extern "system" fn() -> *mut c_void>(b"GetCurrentProcess\0") else {
            return false;
        };
        let Ok(close_handle) = k32.get::<unsafe extern "system" fn(*mut c_void) -> i32>(b"CloseHandle\0") else {
            return false;
        };
        let Ok(open_token) = adv.get::<unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32>(b"OpenProcessToken\0") else {
            return false;
        };
        let Ok(get_token_info) = adv.get::<unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32, *mut u32) -> i32>(b"GetTokenInformation\0") else {
            return false;
        };

        let mut token = std::ptr::null_mut();
        if open_token(get_cur_proc(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevated: u32 = 0;
        let mut ret_len: u32 = 0;
        let ok = get_token_info(
            token,
            TOKEN_ELEVATION,
            (&mut elevated as *mut u32).cast(),
            4,
            &mut ret_len,
        );
        close_handle(token);
        ok != 0 && elevated != 0
    }
}
