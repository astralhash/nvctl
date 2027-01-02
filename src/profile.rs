use crate::gpu::GpuController;
use crate::nvapi::{FanCurvePoint, LowLatencyMode};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SavedFanMode {
    Firmware,
    Auto,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum OverlayPosition {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    TopBar,
    BottomBar,
}

impl OverlayPosition {
    pub fn is_bar(self) -> bool {
        matches!(self, Self::TopBar | Self::BottomBar)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::TopLeft => "Top-Left",
            Self::TopRight => "Top-Right",
            Self::BottomLeft => "Bottom-Left",
            Self::BottomRight => "Bottom-Right",
            Self::TopBar => "Top Bar",
            Self::BottomBar => "Bottom Bar",
        }
    }
}

pub const OVERLAY_SCALE_OPTIONS: [u32; 5] = [100, 125, 150, 175, 200];

fn default_overlay_scale_pct() -> u32 {
    100
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlaySettings {
    #[serde(default)]
    pub position: OverlayPosition,
    #[serde(default = "default_overlay_scale_pct")]
    pub scale_pct: u32,
    #[serde(default)]
    pub hide_on_desktop: bool,
}

impl Default for OverlaySettings {
    fn default() -> Self {
        Self {
            position: OverlayPosition::TopLeft,
            scale_pct: 100,
            hide_on_desktop: false,
        }
    }
}

impl OverlaySettings {
    pub fn scale_factor(self) -> f32 {
        (self.scale_pct.clamp(100, 200) as f32) / 100.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub core_offset_mhz: i32,
    pub mem_offset_mhz: i32,
    pub power_limit_w: Option<u32>,
    #[serde(default)]
    pub voltage_boost_pct: u32,
    #[serde(default)]
    pub max_core_clock_mhz: u32,
    #[serde(default)]
    pub fan_mode: Option<SavedFanMode>,
    pub firmware_fan_curve: Option<[FanCurvePoint; 3]>,
    #[serde(default)]
    pub manual_fan_pct: Option<u32>,
    pub fps_limit: u32,
    pub low_latency: LowLatencyMode,
    #[serde(default)]
    pub overlay_enabled: bool,
}

impl Profile {
    pub fn effective_fan_mode(&self) -> SavedFanMode {
        match self.fan_mode {
            Some(mode) => mode,
            None => {
                if self.firmware_fan_curve.is_some() {
                    SavedFanMode::Firmware
                } else {
                    SavedFanMode::Auto
                }
            }
        }
    }

    /// Returns true if this profile modifies GPU performance settings (clocks, voltage, clock cap,
    /// or non-default power limit) that could cause instability or a reboot loop.
    pub fn has_performance_overrides(&self, default_power_w: u32) -> bool {
        self.core_offset_mhz != 0
            || self.mem_offset_mhz != 0
            || self.voltage_boost_pct > 0
            || self.max_core_clock_mhz > 0
            || matches!(self.power_limit_w, Some(w) if w > 0 && default_power_w > 0 && w != default_power_w)
    }

    /// Returns a copy of this profile with all performance overrides reset to safe stock values,
    /// preserving non-crashy preferences (fan curve, FPS cap, low latency, overlay).
    pub fn with_stock_performance(&self, default_power_w: u32) -> Self {
        let mut safe = self.clone();
        safe.core_offset_mhz = 0;
        safe.mem_offset_mhz = 0;
        safe.voltage_boost_pct = 0;
        safe.max_core_clock_mhz = 0;
        safe.power_limit_w = if default_power_w > 0 {
            Some(default_power_w)
        } else {
            None
        };
        safe
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FactoryBackup {
    pub firmware_fan_curve: [FanCurvePoint; 3],
}

pub fn config_dir() -> Result<PathBuf> {
    let base = dirs::config_dir().context("Could not resolve %APPDATA% config directory")?;
    let dir = base.join("nvctl");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn sanitize_preset_name(name: &str) -> String {
    let safe: String = name
        .trim()
        .chars()
        .map(|c| if c == ' ' { '-' } else { c })
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    safe
}

pub fn profile_path(name: &str) -> Result<PathBuf> {
    let safe = sanitize_preset_name(name);
    let fname = if safe.is_empty() {
        "default.json".to_string()
    } else {
        format!("{safe}.json")
    };
    Ok(config_dir()?.join(fname))
}

pub fn save_profile(name: &str, profile: &Profile) -> Result<PathBuf> {
    let path = profile_path(name)?;
    let json = serde_json::to_string_pretty(profile)?;
    fs::write(&path, json)?;
    Ok(path)
}

pub fn load_profile(name: &str) -> Result<Profile> {
    let path = profile_path(name)?;
    let data = fs::read_to_string(&path)
        .with_context(|| format!("Profile '{}' not found at {}", name, path.display()))?;
    Ok(serde_json::from_str(&data)?)
}

pub fn delete_profile(name: &str) -> Result<()> {
    let safe = sanitize_preset_name(name);
    if safe.is_empty() || safe.eq_ignore_ascii_case("default") {
        anyhow::bail!("Cannot delete the default startup profile");
    }
    let path = profile_path(&safe)?;
    if path.exists() {
        fs::remove_file(&path)?;
    }
    Ok(())
}

/// Lists all user-saved named presets (excluding `default` and internal state files).
pub fn list_named_presets() -> Vec<String> {
    let Ok(dir) = config_dir() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.eq_ignore_ascii_case("default")
            || stem.eq_ignore_ascii_case("factory_curve")
            || stem.eq_ignore_ascii_case("autotune_state")
            || stem.eq_ignore_ascii_case("overlay_settings")
            || stem.eq_ignore_ascii_case("apply_guard")
        {
            continue;
        }
        if let Ok(data) = fs::read_to_string(&path) {
            if serde_json::from_str::<Profile>(&data).is_ok() {
                names.push(stem.to_string());
            }
        }
    }
    names.sort_by_key(|s| s.to_ascii_lowercase());
    names
}

/// Captures the GPU's factory firmware fan curve once on first run so the user can always restore it.
pub fn ensure_factory_backup(curve: [FanCurvePoint; 3]) -> Result<FactoryBackup> {
    let path = config_dir()?.join("factory_curve.json");
    if path.exists() {
        let data = fs::read_to_string(&path)?;
        if let Ok(backup) = serde_json::from_str::<FactoryBackup>(&data) {
            return Ok(backup);
        }
    }
    let backup = FactoryBackup {
        firmware_fan_curve: curve,
    };
    fs::write(&path, serde_json::to_string_pretty(&backup)?)?;
    Ok(backup)
}

pub fn load_factory_backup() -> Option<[FanCurvePoint; 3]> {
    let path = config_dir().ok()?.join("factory_curve.json");
    let data = fs::read_to_string(path).ok()?;
    serde_json::from_str::<FactoryBackup>(&data)
        .ok()
        .map(|b| b.firmware_fan_curve)
}

pub fn load_overlay_settings() -> OverlaySettings {
    let Ok(dir) = config_dir() else {
        return OverlaySettings::default();
    };
    let path = dir.join("overlay_settings.json");
    let Ok(data) = fs::read_to_string(path) else {
        return OverlaySettings::default();
    };
    serde_json::from_str::<OverlaySettings>(&data).unwrap_or_default()
}

pub fn save_overlay_settings(settings: &OverlaySettings) -> Result<PathBuf> {
    let path = config_dir()?.join("overlay_settings.json");
    let json = serde_json::to_string_pretty(settings)?;
    fs::write(&path, json)?;
    Ok(path)
}

pub fn write_apply_log(message: &str) {
    if let Ok(dir) = config_dir() {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = fs::write(dir.join("last_apply.log"), format!("[{ts}] {message}\n"));
    }
}

pub fn apply_profile(gpu: &GpuController, profile: &Profile) -> Vec<String> {
    let mut notes = Vec::new();
    if let Err(e) = gpu.set_core_offset(profile.core_offset_mhz) {
        notes.push(format!("Core OC: {e}"));
    }
    if let Err(e) = gpu.set_mem_offset(profile.mem_offset_mhz) {
        notes.push(format!("Mem OC: {e}"));
    }
    if let Some(w) = profile.power_limit_w {
        if w > 0 {
            if let Err(e) = gpu.set_power_limit_w(w) {
                notes.push(format!("Power limit: {e}"));
            }
        }
    }
    let effective_vb = if profile.max_core_clock_mhz > 0 {
        0
    } else {
        profile.voltage_boost_pct
    };
    if let Err(e) = gpu.set_core_voltage_boost_pct(effective_vb) {
        if effective_vb > 0 {
            notes.push(format!("Voltage boost: {e}"));
        }
    }
    if let Err(e) = gpu.set_max_core_clock(profile.max_core_clock_mhz) {
        if profile.max_core_clock_mhz > 0 {
            notes.push(format!("Max clock cap: {e}"));
        }
    }
    match profile.effective_fan_mode() {
        SavedFanMode::Firmware => {
            if let Some(curve) = profile.firmware_fan_curve {
                if let Err(e) = gpu.set_firmware_fan_curve(curve) {
                    notes.push(format!("Firmware fan curve: {e}"));
                }
            }
        }
        SavedFanMode::Auto => {
            if let Err(e) = gpu.set_fans_auto() {
                notes.push(format!("Fan auto: {e}"));
            }
        }
        SavedFanMode::Manual => {
            if let Some(pct) = profile.manual_fan_pct {
                if let Err(e) = gpu.set_fans_manual(pct) {
                    notes.push(format!("Fan manual: {e}"));
                }
            } else if let Err(e) = gpu.set_fans_auto() {
                notes.push(format!("Fan auto: {e}"));
            }
        }
    }
    if let Err(e) = gpu.set_fps_and_low_latency(profile.fps_limit, profile.low_latency) {
        notes.push(format!("FPS/Low Latency: {e}"));
    }
    if profile.overlay_enabled {
        if let Err(e) = crate::overlay::spawn_overlay_if_not_running(Some(gpu.gpu_index()), true) {
            notes.push(format!("Overlay: {e}"));
        }
    }
    let summary = if notes.is_empty() {
        format!(
            "OK: core={:+} mem={:+} power={:?}W vboost={}% max_clock={}MHz fan={:?} manual={:?}% fps={} ll={:?} overlay={}",
            profile.core_offset_mhz,
            profile.mem_offset_mhz,
            profile.power_limit_w,
            effective_vb,
            profile.max_core_clock_mhz,
            profile.effective_fan_mode(),
            profile.manual_fan_pct,
            profile.fps_limit,
            profile.low_latency,
            profile.overlay_enabled
        )
    } else {
        format!("WARNINGS: {}", notes.join(" | "))
    };
    write_apply_log(&summary);
    notes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_profile_without_overlay_field_defaults_false() {
        let json = r#"{
            "core_offset_mhz": 100,
            "mem_offset_mhz": 500,
            "power_limit_w": 200,
            "firmware_fan_curve": null,
            "fps_limit": 144,
            "low_latency": "On"
        }"#;
        let profile: Profile = serde_json::from_str(json).expect("legacy profile should parse");
        assert!(!profile.overlay_enabled);
        assert_eq!(profile.core_offset_mhz, 100);
        assert_eq!(profile.fps_limit, 144);
        assert_eq!(profile.effective_fan_mode(), SavedFanMode::Auto);
    }

    #[test]
    fn profile_roundtrips_overlay_enabled() {
        let profile = Profile {
            core_offset_mhz: 120,
            mem_offset_mhz: 400,
            power_limit_w: Some(220),
            voltage_boost_pct: 25,
            max_core_clock_mhz: 2850,
            fan_mode: Some(SavedFanMode::Manual),
            firmware_fan_curve: None,
            manual_fan_pct: Some(65),
            fps_limit: 0,
            low_latency: LowLatencyMode::Off,
            overlay_enabled: true,
        };
        let json = serde_json::to_string(&profile).expect("serialize profile");
        let parsed: Profile = serde_json::from_str(&json).expect("deserialize profile");
        assert!(parsed.overlay_enabled);
        assert_eq!(parsed.voltage_boost_pct, 25);
        assert_eq!(parsed.max_core_clock_mhz, 2850);
        assert_eq!(parsed.effective_fan_mode(), SavedFanMode::Manual);
        assert_eq!(parsed.manual_fan_pct, Some(65));
    }

    #[test]
    fn sanitize_preset_name_converts_spaces_and_strips_symbols() {
        assert_eq!(sanitize_preset_name("  Silent UV 2700! "), "Silent-UV-2700");
        assert_eq!(sanitize_preset_name("quiet_game-1"), "quiet_game-1");
        assert_eq!(sanitize_preset_name("   "), "");
    }

    #[test]
    fn overlay_settings_defaults_and_roundtrips() {
        let empty: OverlaySettings = serde_json::from_str("{}").expect("empty defaults");
        assert_eq!(empty.position, OverlayPosition::TopLeft);
        assert_eq!(empty.scale_pct, 100);
        assert!(!empty.hide_on_desktop);

        let custom = OverlaySettings {
            position: OverlayPosition::BottomBar,
            scale_pct: 150,
            hide_on_desktop: true,
        };
        let json = serde_json::to_string(&custom).expect("serialize overlay settings");
        let parsed: OverlaySettings =
            serde_json::from_str(&json).expect("deserialize overlay settings");
        assert_eq!(parsed, custom);
        assert!(parsed.position.is_bar());
        assert!(parsed.hide_on_desktop);
        assert!((parsed.scale_factor() - 1.5).abs() < 0.001);
    }

    #[test]
    fn performance_override_detection_and_stock_fallback_preserve_non_oc_settings() {
        let stock = Profile {
            core_offset_mhz: 0,
            mem_offset_mhz: 0,
            power_limit_w: Some(200),
            voltage_boost_pct: 0,
            max_core_clock_mhz: 0,
            fan_mode: Some(SavedFanMode::Auto),
            firmware_fan_curve: None,
            manual_fan_pct: None,
            fps_limit: 144,
            low_latency: LowLatencyMode::On,
            overlay_enabled: true,
        };
        assert!(!stock.has_performance_overrides(200));
        assert!(stock.has_performance_overrides(250));

        let oc = Profile {
            core_offset_mhz: 200,
            mem_offset_mhz: 800,
            power_limit_w: Some(260),
            voltage_boost_pct: 50,
            max_core_clock_mhz: 2900,
            ..stock.clone()
        };
        assert!(oc.has_performance_overrides(200));

        let safe = oc.with_stock_performance(200);
        assert!(!safe.has_performance_overrides(200));
        assert_eq!(safe.core_offset_mhz, 0);
        assert_eq!(safe.mem_offset_mhz, 0);
        assert_eq!(safe.voltage_boost_pct, 0);
        assert_eq!(safe.max_core_clock_mhz, 0);
        assert_eq!(safe.power_limit_w, Some(200));
        assert_eq!(safe.fps_limit, 144);
        assert_eq!(safe.low_latency, LowLatencyMode::On);
        assert!(safe.overlay_enabled);
    }
}
