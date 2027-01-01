use crate::gpu::GpuController;
use crate::profile::{self, Profile};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Post-apply stability window (seconds) during startup auto-apply before marking settings verified.
pub const STABILITY_WINDOW_SECS: u64 = 15;
/// How often to probe GPU responsiveness during the stability window.
pub const STABILITY_POLL_SECS: u64 = 3;
/// Rolling window (seconds) for detecting repeated rapid reboots after auto-apply.
pub const BOOT_LOOP_WINDOW_SECS: u64 = 300;
/// Number of prior distinct boots within `BOOT_LOOP_WINDOW_SECS` that triggers reboot-loop fallback
/// on the next boot (2 prior boots => 3rd boot in 5 minutes trips fallback).
pub const BOOT_LOOP_MAX_PRIOR_BOOTS: usize = 2;
/// Tolerance (seconds) when comparing estimated boot epoch timestamps to treat them as the same boot.
pub const BOOT_EPOCH_TOLERANCE_SECS: u64 = 5;

const GUARD_FILENAME: &str = "apply_guard.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootApplyRecord {
    pub boot_epoch_secs: u64,
    pub applied_at_unix: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApplyGuardState {
    pub profile_name: String,
    /// True strictly while `apply_profile` is executing (process crash/TDR mid-apply).
    #[serde(default)]
    pub applying_in_progress: bool,
    /// True from before `apply_profile` until the post-apply stability window completes.
    #[serde(default)]
    pub pending_verification: bool,
    #[serde(default)]
    pub applied_at_unix: u64,
    #[serde(default)]
    pub boot_epoch_secs: u64,
    /// Distinct recent boots where performance overrides were auto-applied.
    #[serde(default)]
    pub recent_apply_boots: Vec<BootApplyRecord>,
    /// True once auto-fallback has tripped; stays active until the user clears it or applies new settings.
    #[serde(default)]
    pub fallback_active: bool,
    #[serde(default)]
    pub fallback_reason: Option<String>,
    /// Human-readable summary of the performance settings that were bypassed.
    #[serde(default)]
    pub tripped_summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardDecision {
    Proceed,
    BypassShiftHeld,
    Fallback {
        reason: String,
        already_active: bool,
        tripped_summary: Option<String>,
    },
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(windows)]
pub fn system_uptime_secs() -> u64 {
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() / 1000 }
}

#[cfg(not(windows))]
pub fn system_uptime_secs() -> u64 {
    0
}

pub fn current_boot_epoch_secs() -> u64 {
    now_unix_secs().saturating_sub(system_uptime_secs())
}

#[cfg(windows)]
pub fn is_shift_held() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};
    unsafe { (GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0 }
}

#[cfg(not(windows))]
pub fn is_shift_held() -> bool {
    false
}

pub fn is_same_boot(a: u64, b: u64) -> bool {
    a.abs_diff(b) <= BOOT_EPOCH_TOLERANCE_SECS
}

pub fn format_perf_summary(profile: &Profile, default_power_w: u32) -> String {
    let mut parts = Vec::new();
    if profile.core_offset_mhz != 0 {
        parts.push(format!("Core {:+} MHz", profile.core_offset_mhz));
    }
    if profile.mem_offset_mhz != 0 {
        parts.push(format!("Mem {:+} MHz", profile.mem_offset_mhz));
    }
    if profile.max_core_clock_mhz > 0 {
        parts.push(format!("Cap {} MHz", profile.max_core_clock_mhz));
    } else if profile.voltage_boost_pct > 0 {
        parts.push(format!("Voltage +{}%", profile.voltage_boost_pct));
    }
    if let Some(w) = profile.power_limit_w {
        if w > 0 && (default_power_w == 0 || w != default_power_w) {
            parts.push(format!("Power {} W", w));
        }
    }
    if parts.is_empty() {
        "stock settings".to_string()
    } else {
        parts.join(", ")
    }
}

pub fn guard_path() -> Result<PathBuf> {
    Ok(profile::config_dir()?.join(GUARD_FILENAME))
}

pub fn load_state_from(path: &Path) -> Option<ApplyGuardState> {
    let data = fs::read_to_string(path).ok()?;
    serde_json::from_str(&data).ok()
}

pub fn load_state() -> Option<ApplyGuardState> {
    let path = guard_path().ok()?;
    load_state_from(&path)
}

/// Durably writes guard state to disk (write temp + `sync_all` + rename) so an immediate BSOD
/// or hard power-off right after applying GPU clocks still preserves the guard state.
pub fn save_state_to(path: &Path, state: &ApplyGuardState) -> Result<()> {
    let json = serde_json::to_string_pretty(state)?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
    }
    if fs::rename(&tmp, path).is_err() {
        // Fallback if target is momentarily locked on Windows
        let mut f = File::create(path)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

pub fn save_state(state: &ApplyGuardState) -> Result<()> {
    let path = guard_path()?;
    save_state_to(&path, state)
}

/// Pure decision function for whether auto-applying performance settings is safe.
pub fn evaluate_before_apply(
    state: Option<&ApplyGuardState>,
    now_unix: u64,
    current_boot_epoch: u64,
    shift_held: bool,
) -> GuardDecision {
    if shift_held {
        return GuardDecision::BypassShiftHeld;
    }

    let Some(st) = state else {
        return GuardDecision::Proceed;
    };

    if st.fallback_active {
        return GuardDecision::Fallback {
            reason: st
                .fallback_reason
                .clone()
                .unwrap_or_else(|| "Auto-fallback was triggered by a previous crash or reboot".to_string()),
            already_active: true,
            tripped_summary: st.tripped_summary.clone(),
        };
    }

    if st.pending_verification {
        if !is_same_boot(st.boot_epoch_secs, current_boot_epoch) {
            return GuardDecision::Fallback {
                reason: "System rebooted while performance settings were unverified".to_string(),
                already_active: false,
                tripped_summary: st.tripped_summary.clone(),
            };
        }
        if st.applying_in_progress && now_unix.saturating_sub(st.applied_at_unix) >= 2 {
            return GuardDecision::Fallback {
                reason: "Previous apply crashed or terminated unexpectedly while writing GPU clocks".to_string(),
                already_active: false,
                tripped_summary: st.tripped_summary.clone(),
            };
        }
    }

    // Check for repeated rapid reboots across distinct boots within the rolling window.
    let mut prior_boots: Vec<u64> = Vec::new();
    for rec in &st.recent_apply_boots {
        if now_unix.saturating_sub(rec.applied_at_unix) > BOOT_LOOP_WINDOW_SECS {
            continue;
        }
        if is_same_boot(rec.boot_epoch_secs, current_boot_epoch) {
            continue;
        }
        if !prior_boots
            .iter()
            .any(|&b| is_same_boot(b, rec.boot_epoch_secs))
        {
            prior_boots.push(rec.boot_epoch_secs);
        }
    }

    if prior_boots.len() >= BOOT_LOOP_MAX_PRIOR_BOOTS {
        return GuardDecision::Fallback {
            reason: format!(
                "Detected {} reboots within {}s after auto-applying performance settings",
                prior_boots.len() + 1,
                BOOT_LOOP_WINDOW_SECS
            ),
            already_active: false,
            tripped_summary: st.tripped_summary.clone(),
        };
    }

    GuardDecision::Proceed
}

pub fn check_before_apply() -> GuardDecision {
    let st = load_state();
    evaluate_before_apply(
        st.as_ref(),
        now_unix_secs(),
        current_boot_epoch_secs(),
        is_shift_held(),
    )
}

/// Arms the guard on disk BEFORE writing overclock/undervolt/power settings to the GPU.
pub fn arm_before_apply(
    profile_name: &str,
    profile: &Profile,
    default_power_w: u32,
) -> Result<ApplyGuardState> {
    let now = now_unix_secs();
    let boot = current_boot_epoch_secs();
    let mut state = load_state().unwrap_or_default();

    // Prune expired boot records and record this boot once.
    state
        .recent_apply_boots
        .retain(|r| now.saturating_sub(r.applied_at_unix) <= BOOT_LOOP_WINDOW_SECS);
    if let Some(existing) = state
        .recent_apply_boots
        .iter_mut()
        .find(|r| is_same_boot(r.boot_epoch_secs, boot))
    {
        existing.applied_at_unix = now;
    } else {
        state.recent_apply_boots.push(BootApplyRecord {
            boot_epoch_secs: boot,
            applied_at_unix: now,
        });
    }

    state.profile_name = profile_name.to_string();
    state.applying_in_progress = true;
    state.pending_verification = true;
    state.applied_at_unix = now;
    state.boot_epoch_secs = boot;
    state.fallback_active = false;
    state.fallback_reason = None;
    state.tripped_summary = Some(format_perf_summary(profile, default_power_w));

    save_state(&state)?;
    Ok(state)
}

/// Marks the `apply_profile` call itself as finished, while keeping `pending_verification = true`
/// until the post-apply stability window elapses.
pub fn mark_apply_finished() -> Result<()> {
    let Some(mut state) = load_state() else {
        return Ok(());
    };
    state.applying_in_progress = false;
    save_state(&state)
}

/// Marks the applied performance settings as verified stable.
pub fn confirm_stable() -> Result<()> {
    let Some(mut state) = load_state() else {
        return Ok(());
    };
    if state.fallback_active {
        return Ok(());
    }
    state.applying_in_progress = false;
    state.pending_verification = false;
    save_state(&state)
}

/// Persists active auto-fallback state so subsequent boots/launches stay on stock clocks.
pub fn trip_fallback(
    profile_name: &str,
    profile: &Profile,
    default_power_w: u32,
    reason: String,
) -> Result<ApplyGuardState> {
    let now = now_unix_secs();
    let boot = current_boot_epoch_secs();
    let mut state = load_state().unwrap_or_default();
    state.profile_name = profile_name.to_string();
    state.applying_in_progress = false;
    state.pending_verification = false;
    state.applied_at_unix = now;
    state.boot_epoch_secs = boot;
    state.fallback_active = true;
    state.fallback_reason = Some(reason);
    if state.tripped_summary.is_none() {
        state.tripped_summary = Some(format_perf_summary(profile, default_power_w));
    }
    save_state(&state)?;
    Ok(state)
}

/// Clears fallback state and reboot-loop history (called when the user manually applies/resets/saves).
pub fn clear_fallback() -> Result<()> {
    let path = guard_path()?;
    if !path.exists() {
        return Ok(());
    }
    let mut state = load_state_from(&path).unwrap_or_default();
    state.applying_in_progress = false;
    state.pending_verification = false;
    state.fallback_active = false;
    state.fallback_reason = None;
    state.recent_apply_boots.clear();
    save_state_to(&path, &state)
}

/// Waits for `duration_secs`, periodically probing GPU health via `snapshot_fast()`.
/// Returns `Err(reason)` immediately if the GPU stops responding (e.g., driver TDR / hang).
pub fn verify_stability_blocking(gpu: &GpuController, duration_secs: u64) -> Result<(), String> {
    let mut elapsed = 0u64;
    while elapsed < duration_secs {
        let step = (duration_secs - elapsed).min(STABILITY_POLL_SECS);
        std::thread::sleep(Duration::from_secs(step));
        elapsed += step;
        if let Err(e) = gpu.snapshot_fast() {
            return Err(format!(
                "GPU stopped responding during {}s stability check: {e}",
                duration_secs
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_state_proceeds() {
        assert_eq!(
            evaluate_before_apply(None, 10_000, 9_900, false),
            GuardDecision::Proceed
        );
    }

    #[test]
    fn shift_held_always_bypasses() {
        let st = ApplyGuardState {
            fallback_active: true,
            fallback_reason: Some("old".to_string()),
            ..Default::default()
        };
        assert_eq!(
            evaluate_before_apply(Some(&st), 10_000, 9_900, true),
            GuardDecision::BypassShiftHeld
        );
    }

    #[test]
    fn reboot_during_pending_verification_trips_fallback() {
        let st = ApplyGuardState {
            profile_name: "default".to_string(),
            applying_in_progress: false,
            pending_verification: true,
            applied_at_unix: 10_000,
            boot_epoch_secs: 9_950,
            tripped_summary: Some("Core +250 MHz".to_string()),
            ..Default::default()
        };
        // Next boot happened at epoch 10_040 (different from 9_950)
        match evaluate_before_apply(Some(&st), 10_060, 10_040, false) {
            GuardDecision::Fallback {
                already_active,
                tripped_summary,
                ..
            } => {
                assert!(!already_active);
                assert_eq!(tripped_summary.as_deref(), Some("Core +250 MHz"));
            }
            other => panic!("expected Fallback, got {other:?}"),
        }
    }

    #[test]
    fn clean_relaunch_on_same_boot_after_apply_finished_does_not_false_positive() {
        let st = ApplyGuardState {
            profile_name: "default".to_string(),
            applying_in_progress: false,
            pending_verification: true,
            applied_at_unix: 10_000,
            boot_epoch_secs: 9_950,
            ..Default::default()
        };
        // Same boot (within tolerance), apply call already returned
        assert_eq!(
            evaluate_before_apply(Some(&st), 10_005, 9_951, false),
            GuardDecision::Proceed
        );
    }

    #[test]
    fn crash_mid_apply_on_same_boot_trips_fallback() {
        let st = ApplyGuardState {
            profile_name: "default".to_string(),
            applying_in_progress: true,
            pending_verification: true,
            applied_at_unix: 10_000,
            boot_epoch_secs: 9_950,
            ..Default::default()
        };
        assert!(matches!(
            evaluate_before_apply(Some(&st), 10_005, 9_950, false),
            GuardDecision::Fallback {
                already_active: false,
                ..
            }
        ));
    }

    #[test]
    fn single_intentional_reboot_does_not_trip_boot_loop_guard() {
        let st = ApplyGuardState {
            profile_name: "default".to_string(),
            pending_verification: false,
            recent_apply_boots: vec![BootApplyRecord {
                boot_epoch_secs: 9_900,
                applied_at_unix: 9_950,
            }],
            ..Default::default()
        };
        // 2nd boot within 5 minutes (1 prior boot < BOOT_LOOP_MAX_PRIOR_BOOTS=2)
        assert_eq!(
            evaluate_before_apply(Some(&st), 10_050, 10_020, false),
            GuardDecision::Proceed
        );
    }

    #[test]
    fn third_rapid_reboot_within_window_trips_boot_loop_guard() {
        let st = ApplyGuardState {
            profile_name: "default".to_string(),
            pending_verification: false,
            recent_apply_boots: vec![
                BootApplyRecord {
                    boot_epoch_secs: 9_900,
                    applied_at_unix: 9_930,
                },
                BootApplyRecord {
                    boot_epoch_secs: 10_000,
                    applied_at_unix: 10_030,
                },
            ],
            ..Default::default()
        };
        // 3rd boot within 5 minutes -> trips!
        assert!(matches!(
            evaluate_before_apply(Some(&st), 10_120, 10_100, false),
            GuardDecision::Fallback {
                already_active: false,
                ..
            }
        ));
    }

    #[test]
    fn old_reboots_outside_window_expire() {
        let st = ApplyGuardState {
            profile_name: "default".to_string(),
            pending_verification: false,
            recent_apply_boots: vec![
                BootApplyRecord {
                    boot_epoch_secs: 1_000,
                    applied_at_unix: 1_030,
                },
                BootApplyRecord {
                    boot_epoch_secs: 2_000,
                    applied_at_unix: 2_030,
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            evaluate_before_apply(Some(&st), 10_000, 9_950, false),
            GuardDecision::Proceed
        );
    }

    #[test]
    fn active_fallback_stays_latched_across_reboots() {
        let st = ApplyGuardState {
            fallback_active: true,
            fallback_reason: Some("Previous crash".to_string()),
            tripped_summary: Some("Core +300 MHz".to_string()),
            ..Default::default()
        };
        assert_eq!(
            evaluate_before_apply(Some(&st), 99_999, 99_900, false),
            GuardDecision::Fallback {
                reason: "Previous crash".to_string(),
                already_active: true,
                tripped_summary: Some("Core +300 MHz".to_string()),
            }
        );
    }

    #[test]
    fn state_save_and_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "nvctl_fallback_test_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join(GUARD_FILENAME);

        let st = ApplyGuardState {
            profile_name: "default".to_string(),
            applying_in_progress: false,
            pending_verification: true,
            applied_at_unix: 12_345,
            boot_epoch_secs: 12_000,
            recent_apply_boots: vec![BootApplyRecord {
                boot_epoch_secs: 12_000,
                applied_at_unix: 12_345,
            }],
            fallback_active: false,
            fallback_reason: None,
            tripped_summary: Some("Core +150 MHz, Mem +500 MHz".to_string()),
        };

        save_state_to(&path, &st).expect("save guard state");
        let loaded = load_state_from(&path).expect("load guard state");
        assert_eq!(loaded.profile_name, "default");
        assert!(loaded.pending_verification);
        assert_eq!(loaded.boot_epoch_secs, 12_000);
        assert_eq!(loaded.recent_apply_boots.len(), 1);
        assert_eq!(
            loaded.tripped_summary.as_deref(),
            Some("Core +150 MHz, Mem +500 MHz")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
