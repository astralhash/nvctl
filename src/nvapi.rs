use anyhow::{Context, Result, anyhow};
use libloading::{Library, Symbol};
use serde::{Deserialize, Serialize};
use std::ffi::{c_int, c_void};
use std::mem::size_of;

// NVAPI QueryInterface IDs
const ID_INITIALIZE: u32 = 0x0150E828;
const ID_ENUM_PHYSICAL_GPUS: u32 = 0xE5AC921F;

const ID_CLIENT_FAN_COOLERS_GET_INFO: u32 = 0xFB85B01E;
const ID_CLIENT_FAN_COOLERS_GET_STATUS: u32 = 0x35AED5E8;
const ID_CLIENT_FAN_COOLERS_GET_CONTROL: u32 = 0x814B209F;
const ID_CLIENT_FAN_COOLERS_SET_CONTROL: u32 = 0xA58971A5;

const ID_CLIENT_FAN_POLICIES_GET_CONTROL: u32 = 0xE543C540;
const ID_CLIENT_FAN_POLICIES_SET_CONTROL: u32 = 0xC181947A;

const ID_GET_CURRENT_VOLTAGE: u32 = 0x465F9BCF;
const ID_GET_CORE_VOLTAGE_BOOST_PERCENT: u32 = 0x9DF23CA1;
const ID_SET_CORE_VOLTAGE_BOOST_PERCENT: u32 = 0xB9306D9B;

const ID_DRS_CREATE_SESSION: u32 = 0x0694D52E;
const ID_DRS_LOAD_SETTINGS: u32 = 0x375DBD6B;
const ID_DRS_GET_BASE_PROFILE: u32 = 0xDA8466A0;
const ID_DRS_GET_SETTING: u32 = 0x73BF8338;
const ID_DRS_SET_SETTING: u32 = 0x577DD202;
const ID_DRS_SAVE_SETTINGS: u32 = 0xFCBC7E14;
const ID_DRS_DESTROY_SESSION: u32 = 0xDAD9CFF8;

// DRS Setting IDs (verified via NvAPI_DRS_EnumAvailableSettingIds on Driver 621.47)
const DRS_FRL_FPS_ID: u32 = 0x10835002; // Frame Rate Limiter
const DRS_PRERENDER_LIMIT_ID: u32 = 0x007BA09E; // Maximum pre-rendered frames (0=App/Off, 1=Low Latency)
const NVAPI_SETTING_NOT_FOUND: c_int = -160;

const MAX_FAN_COOLERS: usize = 32;

// --- ClientFanCoolers v1 structs ---

#[repr(C)]
#[derive(Clone, Copy)]
struct FanCoolerInfoEntry {
    cooler_id: u32,
    rsvd0: u32,
    min_rpm: u32,
    max_rpm: u32,
    rsvd1: [u32; 8],
}

#[repr(C)]
struct NvGpuClientFanCoolersInfoV1 {
    version: u32,
    rsvd0: u32,
    count: u32,
    rsvd1: [u32; 8],
    entries: [FanCoolerInfoEntry; MAX_FAN_COOLERS],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FanCoolerStatusEntry {
    cooler_id: u32,
    current_rpm: u32,
    current_min_level: u32,
    current_max_level: u32,
    current_level: u32,
    rsvd: [u32; 8],
}

#[repr(C)]
struct NvGpuClientFanCoolersStatusV1 {
    version: u32,
    count: u32,
    rsvd: [u32; 8],
    entries: [FanCoolerStatusEntry; MAX_FAN_COOLERS],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FanCoolerControlEntry {
    cooler_id: u32,
    level: u32,
    control_mode: u32, // 0 = auto/firmware, 1 = manual
    rsvd: [u32; 8],
}

#[repr(C)]
struct NvGpuClientFanCoolersControlV1 {
    version: u32,
    rsvd0: u32,
    count: u32,
    rsvd1: [u32; 8],
    entries: [FanCoolerControlEntry; MAX_FAN_COOLERS],
}

// --- ClientFanPolicies v2 structs (3-point GPU firmware fan curve) ---

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FanCurvePointRaw {
    temp_fxp24_8: u32, // temp_c * 256
    pwm_fxp0_16: u32,  // round(pct / 100.0 * 65536.0)
    rpm: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FanPolicyControlEntry {
    rsvd0: u32,
    rsvd1: u32,
    policy_id: u32,
    points: [FanCurvePointRaw; 3],
    rsvd2: u32,
}

#[repr(C)]
struct NvGpuClientFanPoliciesControlV2 {
    version: u32,
    count: u32,
    rsvd: u32,
    entries: [FanPolicyControlEntry; 4],
}

// --- DRS Setting struct (12320 bytes) ---

#[repr(C)]
struct NvDrsSettingValue {
    dword_value: u32,
    _pad: [u8; 4096],
}

#[repr(C)]
struct NvDrsSetting {
    version: u32,
    setting_name: [u16; 2048],
    setting_id: u32,
    setting_type: u32, // 0 = NVDRS_DWORD_TYPE
    setting_location: u32,
    is_current_predefined: u32,
    is_predefined_valid: u32,
    predefined_value: NvDrsSettingValue,
    current_value: NvDrsSettingValue,
}

#[repr(C)]
struct NvGpuCurrentVoltageV1 {
    version: u32,
    flags: u32,
    rsvd0: [u32; 8],
    voltage_uv: u32,
    rsvd1: [u32; 8],
}

#[repr(C)]
struct NvGpuCoreVoltageBoostPercentV1 {
    version: u32,
    percent: u32,
    rsvd: [u32; 8],
}

const _: () = {
    assert!(size_of::<NvGpuClientFanCoolersInfoV1>() == 1580);
    assert!(size_of::<NvGpuClientFanCoolersStatusV1>() == 1704);
    assert!(size_of::<NvGpuClientFanCoolersControlV1>() == 1452);
    assert!(size_of::<NvGpuClientFanPoliciesControlV2>() == 220);
    assert!(size_of::<NvDrsSetting>() == 12320);
    assert!(size_of::<NvGpuCurrentVoltageV1>() == 76);
    assert!(size_of::<NvGpuCoreVoltageBoostPercentV1>() == 40);
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanCurvePoint {
    pub temp_c: u32,
    pub speed_pct: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FanMode {
    Auto,
    Manual,
}

#[derive(Debug, Clone)]
pub struct FanStatus {
    pub cooler_id: u32,
    pub rpm: u32,
    pub speed_pct: u32,
    pub min_pct: u32,
    pub max_pct: u32,
    pub min_rpm: u32,
    pub max_rpm: u32,
    pub mode: FanMode,
}

#[derive(Debug, Clone, Copy)]
pub struct FanFirmwareLimits {
    pub min_pct: u32,
    pub max_pct: u32,
    pub min_rpm: u32,
    pub max_rpm: u32,
    pub min_temp_c: u32,
    pub max_temp_c: u32,
}

impl FanFirmwareLimits {
    pub fn from_fans(fans: &[FanStatus]) -> Self {
        if let Some(f) = fans.first() {
            Self {
                min_pct: f.min_pct.min(100),
                max_pct: f.max_pct.clamp(f.min_pct, 100),
                min_rpm: f.min_rpm,
                max_rpm: f.max_rpm.max(f.min_rpm),
                min_temp_c: 25,
                max_temp_c: 95,
            }
        } else {
            Self::default()
        }
    }
}

impl Default for FanFirmwareLimits {
    fn default() -> Self {
        Self {
            min_pct: 30,
            max_pct: 100,
            min_rpm: 1300,
            max_rpm: 3600,
            min_temp_c: 25,
            max_temp_c: 95,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LowLatencyMode {
    Off,
    On,
    Ultra,
}

impl LowLatencyMode {
    pub fn to_dword(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::On | Self::Ultra => 1,
        }
    }

    pub fn from_dword(v: u32) -> Self {
        match v {
            1 => Self::On,
            _ => Self::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off (App)",
            Self::On | Self::Ultra => "On (1 frame)",
        }
    }
}

pub struct NvApi {
    _lib: Library,
    qi: unsafe extern "C" fn(u32) -> *const c_void,
    gpu: *mut c_void,
}

unsafe impl Send for NvApi {}

impl NvApi {
    pub fn open(gpu_index: usize) -> Result<Self> {
        let lib = unsafe { Library::new("nvapi64.dll") }
            .context("Failed to load nvapi64.dll — is the NVIDIA driver installed?")?;

        let qi: unsafe extern "C" fn(u32) -> *const c_void = unsafe {
            let sym: Symbol<unsafe extern "C" fn(u32) -> *const c_void> = lib
                .get(b"nvapi_QueryInterface\0")
                .context("missing nvapi_QueryInterface")?;
            *sym
        };

        let init: unsafe extern "C" fn() -> c_int = resolve_fn(qi, ID_INITIALIZE, "NvAPI_Initialize")?;
        check_nvapi("NvAPI_Initialize", unsafe { init() })?;

        let enum_gpus: unsafe extern "C" fn(*mut *mut c_void, *mut u32) -> c_int =
            resolve_fn(qi, ID_ENUM_PHYSICAL_GPUS, "NvAPI_EnumPhysicalGPUs")?;
        let mut gpus = [std::ptr::null_mut(); 64];
        let mut count = 0u32;
        check_nvapi("NvAPI_EnumPhysicalGPUs", unsafe {
            enum_gpus(gpus.as_mut_ptr(), &mut count)
        })?;

        if gpu_index >= count as usize {
            return Err(anyhow!(
                "GPU index {gpu_index} out of range (found {count} NVIDIA GPU(s))"
            ));
        }

        Ok(Self {
            _lib: lib,
            qi,
            gpu: gpus[gpu_index],
        })
    }

    pub fn read_fans(&self) -> Result<Vec<FanStatus>> {
        let get_info: unsafe extern "C" fn(*mut c_void, *mut NvGpuClientFanCoolersInfoV1) -> c_int =
            resolve_fn(self.qi, ID_CLIENT_FAN_COOLERS_GET_INFO, "ClientFanCoolersGetInfo")?;
        let get_status: unsafe extern "C" fn(*mut c_void, *mut NvGpuClientFanCoolersStatusV1) -> c_int =
            resolve_fn(self.qi, ID_CLIENT_FAN_COOLERS_GET_STATUS, "ClientFanCoolersGetStatus")?;
        let get_ctrl: unsafe extern "C" fn(*mut c_void, *mut NvGpuClientFanCoolersControlV1) -> c_int =
            resolve_fn(self.qi, ID_CLIENT_FAN_COOLERS_GET_CONTROL, "ClientFanCoolersGetControl")?;

        let mut info: NvGpuClientFanCoolersInfoV1 = unsafe { std::mem::zeroed() };
        info.version = (size_of::<NvGpuClientFanCoolersInfoV1>() as u32) | (1 << 16);
        check_nvapi("ClientFanCoolersGetInfo", unsafe { get_info(self.gpu, &mut info) })?;

        let mut status: NvGpuClientFanCoolersStatusV1 = unsafe { std::mem::zeroed() };
        status.version = (size_of::<NvGpuClientFanCoolersStatusV1>() as u32) | (1 << 16);
        check_nvapi("ClientFanCoolersGetStatus", unsafe {
            get_status(self.gpu, &mut status)
        })?;

        let mut ctrl: NvGpuClientFanCoolersControlV1 = unsafe { std::mem::zeroed() };
        ctrl.version = (size_of::<NvGpuClientFanCoolersControlV1>() as u32) | (1 << 16);
        check_nvapi("ClientFanCoolersGetControl", unsafe {
            get_ctrl(self.gpu, &mut ctrl)
        })?;

        let count = (status.count as usize).min(MAX_FAN_COOLERS);
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let st = status.entries[i];
            let inf = info.entries[i];
            let ct = ctrl.entries[i];
            out.push(FanStatus {
                cooler_id: st.cooler_id,
                rpm: st.current_rpm,
                speed_pct: st.current_level,
                min_pct: st.current_min_level,
                max_pct: st.current_max_level,
                min_rpm: inf.min_rpm,
                max_rpm: inf.max_rpm,
                mode: if ct.control_mode == 1 {
                    FanMode::Manual
                } else {
                    FanMode::Auto
                },
            });
        }
        Ok(out)
    }

    pub fn set_fans_auto(&self) -> Result<()> {
        self.set_fan_cooler_control(FanMode::Auto, 0)
    }

    pub fn set_fans_manual(&self, speed_pct: u32) -> Result<()> {
        let clamped = speed_pct.clamp(0, 100);
        self.set_fan_cooler_control(FanMode::Manual, clamped)
    }

    fn set_fan_cooler_control(&self, mode: FanMode, speed_pct: u32) -> Result<()> {
        let get_ctrl: unsafe extern "C" fn(*mut c_void, *mut NvGpuClientFanCoolersControlV1) -> c_int =
            resolve_fn(self.qi, ID_CLIENT_FAN_COOLERS_GET_CONTROL, "ClientFanCoolersGetControl")?;
        let set_ctrl: unsafe extern "C" fn(*mut c_void, *mut NvGpuClientFanCoolersControlV1) -> c_int =
            resolve_fn(self.qi, ID_CLIENT_FAN_COOLERS_SET_CONTROL, "ClientFanCoolersSetControl")?;

        let mut ctrl: NvGpuClientFanCoolersControlV1 = unsafe { std::mem::zeroed() };
        ctrl.version = (size_of::<NvGpuClientFanCoolersControlV1>() as u32) | (1 << 16);
        check_nvapi("ClientFanCoolersGetControl", unsafe {
            get_ctrl(self.gpu, &mut ctrl)
        })?;

        let count = (ctrl.count as usize).min(MAX_FAN_COOLERS);
        for i in 0..count {
            match mode {
                FanMode::Auto => {
                    ctrl.entries[i].control_mode = 0;
                    ctrl.entries[i].level = 0;
                }
                FanMode::Manual => {
                    ctrl.entries[i].control_mode = 1;
                    ctrl.entries[i].level = speed_pct;
                }
            }
        }

        check_nvapi("ClientFanCoolersSetControl", unsafe {
            set_ctrl(self.gpu, &mut ctrl)
        })
    }

    pub fn read_firmware_fan_curve(&self) -> Result<[FanCurvePoint; 3]> {
        let get_pol: unsafe extern "C" fn(*mut c_void, *mut NvGpuClientFanPoliciesControlV2) -> c_int =
            resolve_fn(
                self.qi,
                ID_CLIENT_FAN_POLICIES_GET_CONTROL,
                "ClientFanPoliciesGetControl",
            )?;

        let mut pol: NvGpuClientFanPoliciesControlV2 = unsafe { std::mem::zeroed() };
        pol.version = (size_of::<NvGpuClientFanPoliciesControlV2>() as u32) | (2 << 16);
        check_nvapi("ClientFanPoliciesGetControl", unsafe {
            get_pol(self.gpu, &mut pol)
        })?;

        if pol.count == 0 {
            return Err(anyhow!("GPU reported 0 firmware fan policies"));
        }

        let raw = pol.entries[0].points;
        let mut pts = [FanCurvePoint { temp_c: 0, speed_pct: 0 }; 3];
        for i in 0..3 {
            let temp_c = ((raw[i].temp_fxp24_8 as f64) / 256.0).round() as u32;
            let speed_pct = (((raw[i].pwm_fxp0_16 as f64) / 65536.0) * 100.0)
                .round()
                .clamp(0.0, 100.0) as u32;
            pts[i] = FanCurvePoint { temp_c, speed_pct };
        }
        Ok(pts)
    }

    pub fn read_fan_firmware_limits(&self) -> FanFirmwareLimits {
        let fans = self.read_fans().unwrap_or_default();
        FanFirmwareLimits::from_fans(&fans)
    }

    pub fn set_firmware_fan_curve(&self, points: [FanCurvePoint; 3]) -> Result<()> {
        // Validate monotonic curve required by NVIDIA PMU/GSP firmware
        if !(points[0].temp_c < points[1].temp_c && points[1].temp_c < points[2].temp_c) {
            return Err(anyhow!(
                "Firmware curve temperatures must be strictly increasing (e.g. 50°C < 70°C < 85°C)"
            ));
        }
        if !(points[0].speed_pct <= points[1].speed_pct
            && points[1].speed_pct <= points[2].speed_pct)
        {
            return Err(anyhow!(
                "Firmware curve fan speeds must be non-decreasing (e.g. 30% <= 60% <= 90%)"
            ));
        }

        // First make sure coolers are in Auto/Firmware mode so the firmware policy controls them.
        let _ = self.set_fans_auto();

        let limits = self.read_fan_firmware_limits();

        let get_pol: unsafe extern "C" fn(*mut c_void, *mut NvGpuClientFanPoliciesControlV2) -> c_int =
            resolve_fn(
                self.qi,
                ID_CLIENT_FAN_POLICIES_GET_CONTROL,
                "ClientFanPoliciesGetControl",
            )?;
        let set_pol: unsafe extern "C" fn(*mut c_void, *mut NvGpuClientFanPoliciesControlV2) -> c_int =
            resolve_fn(
                self.qi,
                ID_CLIENT_FAN_POLICIES_SET_CONTROL,
                "ClientFanPoliciesSetControl",
            )?;

        let mut pol: NvGpuClientFanPoliciesControlV2 = unsafe { std::mem::zeroed() };
        pol.version = (size_of::<NvGpuClientFanPoliciesControlV2>() as u32) | (2 << 16);
        check_nvapi("ClientFanPoliciesGetControl", unsafe {
            get_pol(self.gpu, &mut pol)
        })?;

        let pct_span = limits.max_pct.saturating_sub(limits.min_pct).max(1) as f64;
        let rpm_span = limits.max_rpm.saturating_sub(limits.min_rpm) as f64;

        let count = (pol.count as usize).min(4);
        for e in 0..count {
            for i in 0..3 {
                let pt = points[i];
                let pct = pt.speed_pct.clamp(limits.min_pct, limits.max_pct);
                let temp_fxp = pt.temp_c.clamp(limits.min_temp_c, limits.max_temp_c) * 256;
                let pwm_fxp = (((pct as f64) / 100.0) * 65536.0)
                    .round()
                    .clamp(0.0, 65535.0) as u32;
                let frac = ((pct.saturating_sub(limits.min_pct)) as f64 / pct_span).clamp(0.0, 1.0);
                let rpm = (limits.min_rpm as f64 + frac * rpm_span).round() as u32;
                pol.entries[e].points[i] = FanCurvePointRaw {
                    temp_fxp24_8: temp_fxp,
                    pwm_fxp0_16: pwm_fxp,
                    rpm,
                };
            }
        }

        check_nvapi("ClientFanPoliciesSetControl", unsafe {
            set_pol(self.gpu, &mut pol)
        })
    }

    pub fn read_core_voltage_mv(&self) -> Result<u32> {
        let get_v: unsafe extern "C" fn(*mut c_void, *mut NvGpuCurrentVoltageV1) -> c_int =
            resolve_fn(self.qi, ID_GET_CURRENT_VOLTAGE, "GPU_GetCurrentVoltage")?;
        let mut st: NvGpuCurrentVoltageV1 = unsafe { std::mem::zeroed() };
        st.version = (size_of::<NvGpuCurrentVoltageV1>() as u32) | (1 << 16);
        check_nvapi("GPU_GetCurrentVoltage", unsafe { get_v(self.gpu, &mut st) })?;
        Ok(st.voltage_uv / 1000)
    }

    pub fn read_core_voltage_boost_pct(&self) -> Result<u32> {
        let get_vb: unsafe extern "C" fn(*mut c_void, *mut NvGpuCoreVoltageBoostPercentV1) -> c_int =
            resolve_fn(
                self.qi,
                ID_GET_CORE_VOLTAGE_BOOST_PERCENT,
                "GPU_GetCoreVoltageBoostPercent",
            )?;
        let mut st: NvGpuCoreVoltageBoostPercentV1 = unsafe { std::mem::zeroed() };
        st.version = (size_of::<NvGpuCoreVoltageBoostPercentV1>() as u32) | (1 << 16);
        check_nvapi("GPU_GetCoreVoltageBoostPercent", unsafe {
            get_vb(self.gpu, &mut st)
        })?;
        Ok(st.percent.min(100))
    }

    pub fn set_core_voltage_boost_pct(&self, pct: u32) -> Result<()> {
        let set_vb: unsafe extern "C" fn(*mut c_void, *mut NvGpuCoreVoltageBoostPercentV1) -> c_int =
            resolve_fn(
                self.qi,
                ID_SET_CORE_VOLTAGE_BOOST_PERCENT,
                "GPU_SetCoreVoltageBoostPercent",
            )?;
        let mut st: NvGpuCoreVoltageBoostPercentV1 = unsafe { std::mem::zeroed() };
        st.version = (size_of::<NvGpuCoreVoltageBoostPercentV1>() as u32) | (1 << 16);
        st.percent = pct.min(100);
        check_nvapi("GPU_SetCoreVoltageBoostPercent", unsafe {
            set_vb(self.gpu, &mut st)
        })
    }

    pub fn set_fps_limit(&self, fps: u32) -> Result<()> {
        if fps != 0 && !(20..=1000).contains(&fps) {
            return Err(anyhow!("FPS limit must be 0 (off) or between 20 and 1000"));
        }
        self.write_drs_dwords(&[(DRS_FRL_FPS_ID, fps)])
    }

    pub fn set_low_latency_mode(&self, mode: LowLatencyMode) -> Result<()> {
        self.write_drs_dwords(&[(DRS_PRERENDER_LIMIT_ID, mode.to_dword())])
    }

    /// Reads both global FPS limit and Low Latency Mode in a single DRS session
    /// (loads the NVIDIA driver profile database once instead of twice).
    pub fn read_fps_and_low_latency(&self) -> Result<(u32, LowLatencyMode)> {
        let vals = self.read_drs_dwords(&[DRS_FRL_FPS_ID, DRS_PRERENDER_LIMIT_ID])?;
        Ok((vals[0], LowLatencyMode::from_dword(vals[1])))
    }

    /// Writes both global FPS limit and Low Latency Mode in a single DRS session,
    /// skipping `DRS_SaveSettings` when the active driver profile already matches.
    pub fn set_fps_and_low_latency(&self, fps: u32, mode: LowLatencyMode) -> Result<()> {
        if fps != 0 && !(20..=1000).contains(&fps) {
            return Err(anyhow!("FPS limit must be 0 (off) or between 20 and 1000"));
        }
        self.write_drs_dwords(&[
            (DRS_FRL_FPS_ID, fps),
            (DRS_PRERENDER_LIMIT_ID, mode.to_dword()),
        ])
    }

    fn read_drs_dwords(&self, setting_ids: &[u32]) -> Result<Vec<u32>> {
        let create: unsafe extern "C" fn(*mut *mut c_void) -> c_int =
            resolve_fn(self.qi, ID_DRS_CREATE_SESSION, "DRS_CreateSession")?;
        let load: unsafe extern "C" fn(*mut c_void) -> c_int =
            resolve_fn(self.qi, ID_DRS_LOAD_SETTINGS, "DRS_LoadSettings")?;
        let base: unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> c_int =
            resolve_fn(self.qi, ID_DRS_GET_BASE_PROFILE, "DRS_GetBaseProfile")?;
        let get: unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut NvDrsSetting) -> c_int =
            resolve_fn(self.qi, ID_DRS_GET_SETTING, "DRS_GetSetting")?;
        let destroy: unsafe extern "C" fn(*mut c_void) -> c_int =
            resolve_fn(self.qi, ID_DRS_DESTROY_SESSION, "DRS_DestroySession")?;

        let mut sess = std::ptr::null_mut();
        check_nvapi("DRS_CreateSession", unsafe { create(&mut sess) })?;
        let res = (|| {
            check_nvapi("DRS_LoadSettings", unsafe { load(sess) })?;
            let mut prof = std::ptr::null_mut();
            check_nvapi("DRS_GetBaseProfile", unsafe { base(sess, &mut prof) })?;

            let mut setting: Box<NvDrsSetting> = Box::new(unsafe { std::mem::zeroed() });
            let mut out = Vec::with_capacity(setting_ids.len());
            for &setting_id in setting_ids {
                unsafe {
                    std::ptr::write_bytes(&mut *setting, 0, 1);
                }
                setting.version = (size_of::<NvDrsSetting>() as u32) | (1 << 16);
                let rc = unsafe { get(sess, prof, setting_id, &mut *setting) };
                if rc == NVAPI_SETTING_NOT_FOUND {
                    out.push(0);
                } else {
                    check_nvapi("DRS_GetSetting", rc)?;
                    out.push(setting.current_value.dword_value);
                }
            }
            Ok(out)
        })();
        unsafe {
            let _ = destroy(sess);
        }
        res
    }

    fn write_drs_dwords(&self, updates: &[(u32, u32)]) -> Result<()> {
        let create: unsafe extern "C" fn(*mut *mut c_void) -> c_int =
            resolve_fn(self.qi, ID_DRS_CREATE_SESSION, "DRS_CreateSession")?;
        let load: unsafe extern "C" fn(*mut c_void) -> c_int =
            resolve_fn(self.qi, ID_DRS_LOAD_SETTINGS, "DRS_LoadSettings")?;
        let base: unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> c_int =
            resolve_fn(self.qi, ID_DRS_GET_BASE_PROFILE, "DRS_GetBaseProfile")?;
        let get: unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut NvDrsSetting) -> c_int =
            resolve_fn(self.qi, ID_DRS_GET_SETTING, "DRS_GetSetting")?;
        let set: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut NvDrsSetting) -> c_int =
            resolve_fn(self.qi, ID_DRS_SET_SETTING, "DRS_SetSetting")?;
        let save: unsafe extern "C" fn(*mut c_void) -> c_int =
            resolve_fn(self.qi, ID_DRS_SAVE_SETTINGS, "DRS_SaveSettings")?;
        let destroy: unsafe extern "C" fn(*mut c_void) -> c_int =
            resolve_fn(self.qi, ID_DRS_DESTROY_SESSION, "DRS_DestroySession")?;

        let mut sess = std::ptr::null_mut();
        check_nvapi("DRS_CreateSession", unsafe { create(&mut sess) })?;
        let res = (|| {
            check_nvapi("DRS_LoadSettings", unsafe { load(sess) })?;
            let mut prof = std::ptr::null_mut();
            check_nvapi("DRS_GetBaseProfile", unsafe { base(sess, &mut prof) })?;

            let mut setting: Box<NvDrsSetting> = Box::new(unsafe { std::mem::zeroed() });
            let mut dirty = false;
            for &(setting_id, value) in updates {
                unsafe {
                    std::ptr::write_bytes(&mut *setting, 0, 1);
                }
                setting.version = (size_of::<NvDrsSetting>() as u32) | (1 << 16);
                let rc = unsafe { get(sess, prof, setting_id, &mut *setting) };
                let current = if rc == NVAPI_SETTING_NOT_FOUND {
                    Some(0)
                } else if rc == 0 {
                    Some(setting.current_value.dword_value)
                } else {
                    None
                };
                if current == Some(value) {
                    continue;
                }

                unsafe {
                    std::ptr::write_bytes(&mut *setting, 0, 1);
                }
                setting.version = (size_of::<NvDrsSetting>() as u32) | (1 << 16);
                setting.setting_id = setting_id;
                setting.setting_type = 0; // NVDRS_DWORD_TYPE
                setting.current_value.dword_value = value;
                check_nvapi("DRS_SetSetting", unsafe { set(sess, prof, &mut *setting) })?;
                dirty = true;
            }
            if dirty {
                check_nvapi("DRS_SaveSettings", unsafe { save(sess) })?;
            }
            Ok(())
        })();
        unsafe {
            let _ = destroy(sess);
        }
        res
    }
}

fn resolve_fn<T: Copy>(
    qi: unsafe extern "C" fn(u32) -> *const c_void,
    id: u32,
    name: &str,
) -> Result<T> {
    let ptr = unsafe { qi(id) };
    if ptr.is_null() {
        return Err(anyhow!("NVAPI function {name} (0x{id:08X}) not found"));
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

fn check_nvapi(op: &str, code: c_int) -> Result<()> {
    match code {
        0 => Ok(()),
        -104 => Err(anyhow!("{op}: not supported by this GPU/driver (-104)")),
        -9 => Err(anyhow!("{op}: incompatible struct version (-9)")),
        -1 => Err(anyhow!(
            "{op}: NVAPI error (-1) — check Administrator privileges or parameter bounds"
        )),
        other => Err(anyhow!("{op}: NVAPI status {other}")),
    }
}
