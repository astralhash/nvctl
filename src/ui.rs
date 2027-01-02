use crate::autotune::{self, AutoTuneConfig, AutoTuneEvent, AutoTuneSummary, AutoTuneTarget, StepResult};
use crate::fallback::{self, GuardDecision};
use crate::gpu::{GpuController, GpuSnapshot};
use crate::icon;
use crate::nvapi::{FanCurvePoint, FanFirmwareLimits, FanMode, LowLatencyMode};
use crate::nvml::{PerfCapSeverity, interpret_perf_cap};
use crate::overlay::{self, OverlaySingletonGuard};
use crate::profile::{
    self, OVERLAY_SCALE_OPTIONS, OverlayPosition, OverlaySettings, Profile, SavedFanMode,
};
use crate::startup;
use crate::tray;
use anyhow::Result;
use gpui::{
    App, Bounds, Context, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, PathBuilder, Pixels, Render,
    ScrollEvent, SharedString, StatefulInteractiveElement, Styled, TitlebarOptions, Window,
    WindowBounds, WindowOptions, canvas, div, fill, point, prelude::*, px, rgb, rgba, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::ffi::c_void;
use windows::Win32::Foundation::HWND;
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// Theme palette
const BG_WINDOW: u32 = 0x0f1117;
const BG_CARD: u32 = 0x171b24;
const BG_ELEVATED: u32 = 0x202634;
const BG_ELEVATED_HOVER: u32 = 0x2a3244;
const BG_ELEVATED_ACTIVE: u32 = 0x161b26;
const BORDER: u32 = 0x272e3d;
const TEXT_PRIMARY: u32 = 0xe6edf3;
const TEXT_MUTED: u32 = 0x8b95a7;
const ACCENT: u32 = 0x76b900;
const ACCENT_HOVER: u32 = 0x88d100;
const ACCENT_ACTIVE: u32 = 0x5c9100;
const ACCENT_FLASH: u32 = 0xd2ff6b;
const ACCENT_SUBTLE_BG: u32 = 0x162916;
const ACCENT_SUBTLE_HOVER: u32 = 0x1d361d;
const ACCENT_TEXT: u32 = 0x9ce22b;
const SWITCH_OFF_BG: u32 = 0x2b3344;
const SWITCH_OFF_HOVER: u32 = 0x353f54;
const SWITCH_THUMB_OFF: u32 = 0x94a3b8;
const SWITCH_THUMB_ON: u32 = 0x0b0e13;
const CONFIRM_BG: u32 = 0x1f3d1a;
const CONFIRM_BORDER: u32 = 0x4ade80;
const CONFIRM_TEXT: u32 = 0x86efac;
const WARN: u32 = 0xf59e0b;
const DANGER: u32 = 0xef4444;
const DANGER_BG: u32 = 0x3f1515;
const DANGER_BORDER: u32 = 0xf87171;
const DANGER_TEXT: u32 = 0xfca5a5;

const PLOT_W: f32 = 836.0;
const PLOT_H: f32 = 195.0;
const VF_PLOT_H: f32 = 128.0;
const VF_MIN_CLK: f32 = 500.0;
const VF_MAX_CLK: f32 = 3500.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum MainTab {
    Performance,
    Fans,
    Framerate,
    Overlay,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FanTab {
    Firmware,
    Auto,
    Manual,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OcField {
    Core = 0,
    Mem = 1,
    Power = 2,
    Voltage = 3,
    MaxClock = 4,
}

impl OcField {
    fn idx(self) -> usize {
        self as usize
    }

    fn next(self) -> Self {
        match self {
            Self::Core => Self::Mem,
            Self::Mem => Self::Power,
            Self::Power => Self::Voltage,
            Self::Voltage => Self::MaxClock,
            Self::MaxClock => Self::Core,
        }
    }

    fn allow_negative(self) -> bool {
        matches!(self, Self::Core | Self::Mem)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum VfDragMode {
    Cap,
    Curve { start_x: f32, start_core_offset: i32 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PresetPanel {
    Save,
    Load,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlashStage {
    Pulse,
    Confirm,
}

#[derive(Clone, Copy)]
struct ButtonFlash {
    seq: u64,
    stage: FlashStage,
    is_err: bool,
}

struct NvCtlView {
    gpu: Arc<Mutex<GpuController>>,
    snap: GpuSnapshot,
    focus_handle: FocusHandle,
    main_tab: MainTab,

    // Editable OC state + sliders + numeric entry
    core_offset: i32,
    mem_offset: i32,
    power_limit_w: u32,
    voltage_boost_pct: u32,
    max_core_clock_mhz: u32,
    active_max_core_clock_mhz: u32,
    dragging_slider: Option<OcField>,
    slider_bounds: [Rc<Cell<Bounds<Pixels>>>; 5],
    vf_drag: Option<VfDragMode>,
    vf_plot_bounds: Rc<Cell<Bounds<Pixels>>>,
    vf_history: VecDeque<(u32, u32)>,
    show_vf_trail: bool,
    show_tuning_guide: bool,
    focused_input: Option<OcField>,
    input_buffers: [String; 5],

    // FurMark Auto-Tune state
    autotune_target: AutoTuneTarget,
    autotune_running: bool,
    autotune_cancel: Arc<AtomicBool>,
    autotune_status: String,
    autotune_log: Vec<StepResult>,

    // Editable Fan state
    fan_tab: FanTab,
    curve: [FanCurvePoint; 3],
    manual_fan_pct: u32,
    dragging_point: Option<usize>,
    plot_bounds: Rc<Cell<Bounds<Pixels>>>,

    // Editable FPS limiter state
    fps_limit: u32,
    low_latency: LowLatencyMode,

    // Startup task & overlay process state
    startup_enabled: bool,
    overlay_running: bool,
    overlay_visible: bool,
    overlay_fps: f32,
    overlay_exe: String,
    overlay_settings: OverlaySettings,

    // Session-only stock efficiency baseline (FPS/W, exe_name) — cleared on game change
    stock_efficiency: Option<(f32, String)>,
    stock_capture_settle_ticks: Option<u8>,

    // Named presets Save/Load panel state
    preset_panel: Option<PresetPanel>,
    preset_name_input: String,
    saved_presets: Vec<String>,
    active_preset_name: Option<String>,

    // Feedback banner & button click effects
    status_msg: String,
    status_is_err: bool,
    button_flashes: HashMap<&'static str, ButtonFlash>,
    flash_seq: u64,
}

impl NvCtlView {
    fn new(
        gpu: Arc<Mutex<GpuController>>,
        startup_enabled: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut snap = gpu
            .lock()
            .unwrap()
            .snapshot_fast()
            .expect("Failed to read initial GPU state");

        if let Some(c) = snap.firmware_curve {
            let _ = profile::ensure_factory_backup(c);
        }

        let limits = snap.fan_limits;
        let mut core_offset = snap.telemetry.core_offset.current_mhz;
        let mut mem_offset = snap.telemetry.mem_offset.current_mhz;
        let mut power_limit_w = snap.telemetry.power_limit.current_w;
        let mut voltage_boost_pct = snap.voltage_boost_pct;
        let mut max_core_clock_mhz = 0u32;
        let mut active_max_core_clock_mhz = 0u32;

        let mut curve = snap.firmware_curve.unwrap_or([
            FanCurvePoint {
                temp_c: 55,
                speed_pct: limits.min_pct,
            },
            FanCurvePoint {
                temp_c: 75,
                speed_pct: 60,
            },
            FanCurvePoint {
                temp_c: 85,
                speed_pct: 90,
            },
        ]);
        // Normalize any readback points into the firmware's valid range for editing
        for pt in &mut curve {
            pt.speed_pct = pt.speed_pct.clamp(limits.min_pct, limits.max_pct);
            pt.temp_c = pt.temp_c.clamp(limits.min_temp_c, limits.max_temp_c);
        }

        let mut manual_fan_pct = snap
            .fans
            .first()
            .map(|f| f.speed_pct)
            .unwrap_or(50)
            .clamp(limits.min_pct, limits.max_pct);
        let mut fan_tab = match GpuController::active_fan_mode(&snap.fans) {
            FanMode::Manual => FanTab::Manual,
            FanMode::Auto => FanTab::Firmware,
        };
        let mut fps_limit = snap.fps_limit;
        let mut low_latency = snap.low_latency;
        let mut initial_status =
            "Ready. Drag sliders or click numeric fields to type exact OC/voltage/power values."
                .to_string();
        let mut initial_err = false;
        let mut deferred_apply_profile: Option<Profile> = None;
        let mut deferred_is_guarded_perf = false;
        let mut preserve_initial_status = false;
        let mut deferred_read_drs = false;
        let default_power_w = snap.telemetry.power_limit.default_w;

        // Check if a previous FurMark auto-tune session hard-crashed/rebooted the system
        if let Some((safe_c, safe_m, safe_vb, safe_cap, msg)) =
            autotune::recover_from_crash_state()
        {
            if let Ok(g) = gpu.lock() {
                let _ = g.set_core_offset(safe_c);
                let _ = g.set_mem_offset(safe_m);
                let _ = g.set_core_voltage_boost_pct(safe_vb);
                let _ = g.set_max_core_clock(safe_cap);
                if let Ok(refreshed) = g.snapshot_fast() {
                    snap = refreshed;
                }
            }
            core_offset = safe_c;
            mem_offset = safe_m;
            voltage_boost_pct = safe_vb;
            max_core_clock_mhz = safe_cap;
            active_max_core_clock_mhz = safe_cap;
            initial_status = msg;
            deferred_read_drs = true;

            let recovered_profile = Profile {
                core_offset_mhz: core_offset,
                mem_offset_mhz: mem_offset,
                power_limit_w: Some(power_limit_w),
                voltage_boost_pct,
                max_core_clock_mhz,
                fan_mode: Some(match fan_tab {
                    FanTab::Firmware => SavedFanMode::Firmware,
                    FanTab::Auto => SavedFanMode::Auto,
                    FanTab::Manual => SavedFanMode::Manual,
                }),
                firmware_fan_curve: Some(curve),
                manual_fan_pct: Some(manual_fan_pct),
                fps_limit,
                low_latency,
                overlay_enabled: OverlaySingletonGuard::is_running(),
            };
            let _ = profile::save_profile("default", &recovered_profile);
            let _ = fallback::clear_fallback();
        } else if let Ok(saved) = profile::load_profile("default") {
            let t = &snap.telemetry;
            if let Some(mut c) = saved.firmware_fan_curve {
                for pt in &mut c {
                    pt.speed_pct = pt.speed_pct.clamp(limits.min_pct, limits.max_pct);
                    pt.temp_c = pt.temp_c.clamp(limits.min_temp_c, limits.max_temp_c);
                }
                curve = c;
            }
            if let Some(pct) = saved.manual_fan_pct {
                manual_fan_pct = pct.clamp(limits.min_pct, limits.max_pct);
            }
            fan_tab = match saved.effective_fan_mode() {
                SavedFanMode::Firmware => FanTab::Firmware,
                SavedFanMode::Auto => FanTab::Auto,
                SavedFanMode::Manual => FanTab::Manual,
            };
            fps_limit = saved.fps_limit;
            low_latency = saved.low_latency;
            snap.fps_limit = fps_limit;
            snap.low_latency = low_latency;

            let has_perf = saved.has_performance_overrides(default_power_w);
            let guard_decision = if has_perf {
                fallback::check_before_apply()
            } else {
                GuardDecision::Proceed
            };

            match guard_decision {
                GuardDecision::Fallback {
                    reason,
                    already_active,
                    tripped_summary,
                } => {
                    if !already_active {
                        let _ =
                            fallback::trip_fallback("default", &saved, default_power_w, reason.clone());
                    }
                    core_offset = 0;
                    mem_offset = 0;
                    voltage_boost_pct = 0;
                    max_core_clock_mhz = 0;
                    active_max_core_clock_mhz = 0;
                    if default_power_w > 0 {
                        power_limit_w = default_power_w;
                    }
                    let summary = tripped_summary
                        .unwrap_or_else(|| fallback::format_perf_summary(&saved, default_power_w));
                    initial_status = format!(
                        "Auto-fallback active (skipped {}): {}. Lower settings and click Apply to resume auto-apply.",
                        summary, reason
                    );
                    initial_err = true;
                    preserve_initial_status = true;
                    profile::write_apply_log(&format!("FALLBACK (GUI): {initial_status}"));
                    if snap.is_admin {
                        deferred_apply_profile = Some(saved.with_stock_performance(default_power_w));
                    }
                }
                GuardDecision::BypassShiftHeld => {
                    core_offset = 0;
                    mem_offset = 0;
                    voltage_boost_pct = 0;
                    max_core_clock_mhz = 0;
                    active_max_core_clock_mhz = 0;
                    if default_power_w > 0 {
                        power_limit_w = default_power_w;
                    }
                    initial_status =
                        "Shift held at launch: skipped auto-applying saved OC settings (kept stock clocks)."
                            .to_string();
                    initial_err = true;
                    preserve_initial_status = true;
                    profile::write_apply_log("BYPASS (GUI): Shift held — skipped saved OC settings");
                    if snap.is_admin {
                        deferred_apply_profile = Some(saved.with_stock_performance(default_power_w));
                    }
                }
                GuardDecision::Proceed => {
                    core_offset = saved
                        .core_offset_mhz
                        .clamp(t.core_offset.min_mhz, t.core_offset.max_mhz);
                    mem_offset = saved
                        .mem_offset_mhz
                        .clamp(t.mem_offset.min_mhz, t.mem_offset.max_mhz);
                    if let Some(w) = saved.power_limit_w {
                        if w > 0 {
                            let lo = t.power_limit.min_w;
                            let hi = t.power_limit.max_w.max(lo);
                            power_limit_w = if hi > 0 { w.clamp(lo, hi) } else { w };
                        }
                    }
                    voltage_boost_pct = saved.voltage_boost_pct.min(100);
                    max_core_clock_mhz = saved.max_core_clock_mhz.min(3500);

                    if snap.is_admin {
                        active_max_core_clock_mhz = max_core_clock_mhz;
                        initial_status = "Loaded saved profile.".to_string();
                        deferred_apply_profile = Some(saved);
                        deferred_is_guarded_perf = has_perf;
                    } else {
                        // Non-admin launch: still restore all saved UI values (including max clock cap)
                        // and avoid spamming permission errors if settings are already active via startup task.
                        active_max_core_clock_mhz = max_core_clock_mhz;
                        let needs_admin = snap.telemetry.core_offset.current_mhz != core_offset
                            || snap.telemetry.mem_offset.current_mhz != mem_offset
                            || (power_limit_w > 0
                                && snap.telemetry.power_limit.current_w != power_limit_w);
                        if needs_admin {
                            initial_status =
                                "Loaded saved profile (run as Administrator to apply OC/power/max clock cap)."
                                    .to_string();
                        } else {
                            initial_status = "Loaded saved profile.".to_string();
                        }
                    }
                }
            }
        } else {
            deferred_read_drs = true;
        }

        // Run slow DRS reads / startup profile apply off the UI thread so the first frame paints immediately.
        if let Some(saved) = deferred_apply_profile {
            let gpu_init = gpu.clone();
            let gpu_verify = gpu.clone();
            let saved_for_verify = saved.clone();
            cx.spawn(async move |this, cx| {
                let res = cx
                    .background_executor()
                    .spawn(async move {
                        let g = gpu_init.lock().ok()?;
                        if deferred_is_guarded_perf {
                            let _ = fallback::arm_before_apply("default", &saved, default_power_w);
                        }
                        let errs = profile::apply_profile(&g, &saved);
                        if deferred_is_guarded_perf {
                            let _ = fallback::mark_apply_finished();
                        }
                        let refreshed = g.snapshot_fast().ok();
                        let overlay_running = OverlaySingletonGuard::is_running();
                        Some((
                            errs,
                            refreshed,
                            saved.fps_limit,
                            saved.low_latency,
                            saved.max_core_clock_mhz,
                            overlay_running,
                        ))
                    })
                    .await;
                if let Some((errs, refreshed, saved_fps, saved_ll, saved_cap, overlay_running)) = res
                {
                    let _ = this.update(cx, |view, cx| {
                        if let Some(mut s) = refreshed {
                            s.fps_limit = saved_fps;
                            s.low_latency = saved_ll;
                            view.snap = s;
                        }
                        if errs.iter().any(|e| e.starts_with("Max clock cap:")) {
                            view.active_max_core_clock_mhz = 0;
                        } else {
                            view.active_max_core_clock_mhz = saved_cap.min(3500);
                        }
                        view.overlay_running = overlay_running;
                        if !preserve_initial_status {
                            if errs.is_empty() {
                                view.status_msg = "Loaded & applied saved profile.".to_string();
                                view.status_is_err = false;
                            } else {
                                view.status_msg = format!(
                                    "Loaded saved profile with warnings: {}",
                                    errs.join(" | ")
                                );
                                view.status_is_err = true;
                            }
                        }
                        cx.notify();
                    });

                    // Hold pending_verification across the post-apply stability window while probing GPU health.
                    if deferred_is_guarded_perf {
                        let mut elapsed = 0u64;
                        let mut failed_reason: Option<String> = None;
                        while elapsed < fallback::STABILITY_WINDOW_SECS {
                            let step = (fallback::STABILITY_WINDOW_SECS - elapsed)
                                .min(fallback::STABILITY_POLL_SECS);
                            cx.background_executor()
                                .timer(Duration::from_secs(step))
                                .await;
                            elapsed += step;
                            let probe = gpu_verify
                                .lock()
                                .ok()
                                .and_then(|g| g.snapshot_fast().err().map(|e| e.to_string()));
                            if let Some(err) = probe {
                                failed_reason = Some(format!(
                                    "GPU stopped responding during {}s stability check: {err}",
                                    fallback::STABILITY_WINDOW_SECS
                                ));
                                break;
                            }
                        }

                        if let Some(reason) = failed_reason {
                            if let Ok(g) = gpu_verify.lock() {
                                let safe = saved_for_verify.with_stock_performance(default_power_w);
                                let _ = profile::apply_profile(&g, &safe);
                            }
                            let _ = fallback::trip_fallback(
                                "default",
                                &saved_for_verify,
                                default_power_w,
                                reason.clone(),
                            );
                            let msg = format!(
                                "Auto-fallback triggered: {reason}. Reverted performance settings to stock."
                            );
                            profile::write_apply_log(&format!("FALLBACK (GUI): {msg}"));
                            let _ = this.update(cx, |view, cx| {
                                view.set_oc_value(OcField::Core, 0, true);
                                view.set_oc_value(OcField::Mem, 0, true);
                                view.set_oc_value(OcField::Voltage, 0, true);
                                view.set_oc_value(OcField::MaxClock, 0, true);
                                view.active_max_core_clock_mhz = 0;
                                if default_power_w > 0 {
                                    view.set_oc_value(OcField::Power, default_power_w as i32, true);
                                }
                                view.set_err(msg, cx);
                            });
                        } else {
                            let _ = fallback::confirm_stable();
                        }
                    }
                }
            })
            .detach();
        } else if deferred_read_drs {
            let gpu_init = gpu.clone();
            cx.spawn(async move |this, cx| {
                let drs = cx
                    .background_executor()
                    .spawn(async move {
                        gpu_init
                            .lock()
                            .ok()
                            .and_then(|g| g.read_fps_and_low_latency().ok())
                    })
                    .await;
                if let Some((fps, ll)) = drs {
                    let _ = this.update(cx, |view, cx| {
                        view.fps_limit = fps;
                        view.low_latency = ll;
                        view.snap.fps_limit = fps;
                        view.snap.low_latency = ll;
                        cx.notify();
                    });
                }
            })
            .detach();
        }

        let initial_core = core_offset;
        let initial_mem = mem_offset;
        let initial_vb = voltage_boost_pct;
        let initial_cap = max_core_clock_mhz;

        // Poll lightweight live telemetry off the UI thread every 1s (no DRS disk loads!)
        let gpu_poll = gpu.clone();
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let gpu_bg = gpu_poll.clone();
            let next = cx
                .background_executor()
                .spawn(async move {
                    let live = gpu_bg.lock().ok().and_then(|g| g.poll_live().ok())?;
                    let ov = overlay::read_overlay_live_fps();
                    let ov_vis = tray::query_running_overlay_visible();
                    Some((live, ov, ov_vis))
                })
                .await;
            if let Some((live, ov, ov_vis)) = next {
                let updated = this.update(cx, |view, cx| {
                    view.snap.telemetry = live.telemetry;
                    view.snap.core_voltage_mv = live.core_voltage_mv;
                    view.snap.fans = live.fans;
                    let clk = view.snap.telemetry.core_clock_mhz;
                    let mv = view.snap.core_voltage_mv;
                    if clk >= VF_MIN_CLK as u32 && mv >= 650 {
                        if view.vf_history.len() >= 90 {
                            view.vf_history.pop_front();
                        }
                        view.vf_history.push_back((clk, mv));
                    }
                    view.overlay_running = OverlaySingletonGuard::is_running();
                    view.overlay_visible = ov_vis.unwrap_or(false);
                    if let Some((fps, exe)) = ov {
                        // Clear session stock baseline whenever the active game changes
                        if let Some((_, ref base_exe)) = view.stock_efficiency {
                            if !exe.is_empty()
                                && !base_exe.is_empty()
                                && !exe.eq_ignore_ascii_case(base_exe)
                            {
                                view.stock_efficiency = None;
                                view.stock_capture_settle_ticks = None;
                            }
                        }
                        view.overlay_fps = fps;
                        view.overlay_exe = exe;
                    } else {
                        view.overlay_fps = 0.0;
                        view.overlay_exe.clear();
                    }

                    // Capture a single settled stock efficiency sample after Reset
                    if let Some(ticks_left) = view.stock_capture_settle_ticks {
                        if ticks_left > 0 {
                            view.stock_capture_settle_ticks = Some(ticks_left - 1);
                        } else if view.overlay_fps >= 1.0 && view.snap.telemetry.power_draw_w >= 1.0
                        {
                            let eff = view.overlay_fps / view.snap.telemetry.power_draw_w;
                            view.stock_efficiency = Some((eff, view.overlay_exe.clone()));
                            view.stock_capture_settle_ticks = None;
                        }
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();

        let mut vf_history = VecDeque::with_capacity(90);
        if snap.telemetry.core_clock_mhz >= VF_MIN_CLK as u32 && snap.core_voltage_mv >= 650 {
            vf_history.push_back((snap.telemetry.core_clock_mhz, snap.core_voltage_mv));
        }

        Self {
            gpu,
            snap,
            focus_handle: cx.focus_handle(),
            main_tab: MainTab::Performance,
            core_offset: initial_core,
            mem_offset: initial_mem,
            power_limit_w,
            voltage_boost_pct: initial_vb,
            max_core_clock_mhz: initial_cap,
            active_max_core_clock_mhz,
            dragging_slider: None,
            slider_bounds: [
                Rc::new(Cell::new(Bounds::default())),
                Rc::new(Cell::new(Bounds::default())),
                Rc::new(Cell::new(Bounds::default())),
                Rc::new(Cell::new(Bounds::default())),
                Rc::new(Cell::new(Bounds::default())),
            ],
            vf_drag: None,
            vf_plot_bounds: Rc::new(Cell::new(Bounds::default())),
            vf_history,
            show_vf_trail: false,
            show_tuning_guide: false,
            focused_input: None,
            input_buffers: [
                initial_core.to_string(),
                initial_mem.to_string(),
                power_limit_w.to_string(),
                initial_vb.to_string(),
                initial_cap.to_string(),
            ],
            autotune_target: AutoTuneTarget::Core,
            autotune_running: false,
            autotune_cancel: Arc::new(AtomicBool::new(false)),
            autotune_status: "Idle — 10s FurMark steps, logs every run, scales back on crash.".to_string(),
            autotune_log: autotune::load_state().map(|s| s.history).unwrap_or_default(),
            fan_tab,
            curve,
            manual_fan_pct,
            dragging_point: None,
            plot_bounds: Rc::new(Cell::new(Bounds::default())),
            fps_limit,
            low_latency,
            startup_enabled,
            overlay_running: OverlaySingletonGuard::is_running(),
            overlay_visible: tray::query_running_overlay_visible().unwrap_or(false),
            overlay_fps: 0.0,
            overlay_exe: String::new(),
            overlay_settings: profile::load_overlay_settings(),
            stock_efficiency: None,
            stock_capture_settle_ticks: None,
            preset_panel: None,
            preset_name_input: String::new(),
            saved_presets: profile::list_named_presets(),
            active_preset_name: None,
            status_msg: initial_status,
            status_is_err: initial_err,
            button_flashes: HashMap::new(),
            flash_seq: 0,
        }
    }

    fn trigger_button_flash(
        &mut self,
        id: &'static str,
        is_err: bool,
        confirm_ms: u64,
        cx: &mut Context<Self>,
    ) {
        self.flash_seq = self.flash_seq.wrapping_add(1);
        let seq = self.flash_seq;
        self.button_flashes.insert(
            id,
            ButtonFlash {
                seq,
                stage: FlashStage::Pulse,
                is_err,
            },
        );
        cx.notify();

        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(140))
                .await;
            if confirm_ms > 0 {
                let keep_going = this
                    .update(cx, |view, cx| {
                        if let Some(entry) = view.button_flashes.get_mut(id) {
                            if entry.seq == seq {
                                entry.stage = FlashStage::Confirm;
                                cx.notify();
                                return true;
                            }
                        }
                        false
                    })
                    .unwrap_or(false);
                if !keep_going {
                    return;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(confirm_ms))
                    .await;
            }
            let _ = this.update(cx, |view, cx| {
                if view.button_flashes.get(id).is_some_and(|e| e.seq == seq) {
                    view.button_flashes.remove(id);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn set_ok(&mut self, msg: impl Into<String>, cx: &mut Context<Self>) {
        self.status_msg = msg.into();
        self.status_is_err = false;
        let prev_fps = self.snap.fps_limit;
        let prev_ll = self.snap.low_latency;
        if let Ok(mut s) = self.gpu.lock().unwrap().snapshot_fast() {
            s.fps_limit = prev_fps;
            s.low_latency = prev_ll;
            self.snap = s;
        }
        cx.notify();
    }

    fn set_err(&mut self, msg: impl Into<String>, cx: &mut Context<Self>) {
        self.status_msg = msg.into();
        self.status_is_err = true;
        cx.notify();
    }

    fn temp_to_x(limits: FanFirmwareLimits, temp_c: f32, plot_w: f32) -> f32 {
        let min_t = limits.min_temp_c as f32;
        let max_t = limits.max_temp_c as f32;
        ((temp_c - min_t) / (max_t - min_t)).clamp(0.0, 1.0) * plot_w
    }

    fn pct_to_y(pct: f32) -> f32 {
        (1.0 - (pct / 100.0).clamp(0.0, 1.0)) * PLOT_H
    }

    fn update_dragged_point(&mut self, idx: usize, pos: gpui::Point<Pixels>) {
        let bounds = self.plot_bounds.get();
        let w: f32 = bounds.size.width.into();
        let h: f32 = bounds.size.height.into();
        if w <= 1.0 || h <= 1.0 {
            return;
        }

        let lx: f32 = (pos.x - bounds.origin.x).into();
        let ly: f32 = (pos.y - bounds.origin.y).into();

        let limits = self.snap.fan_limits;
        let min_t = limits.min_temp_c as f32;
        let max_t = limits.max_temp_c as f32;

        let raw_temp = (min_t + (lx / w).clamp(0.0, 1.0) * (max_t - min_t)).round() as u32;
        let raw_pct = ((1.0 - (ly / h).clamp(0.0, 1.0)) * 100.0).round() as u32;

        // Enforce monotonic temperature (at least 2°C apart) & non-decreasing speed within HW limits
        let (t_lo, t_hi, s_lo, s_hi) = match idx {
            0 => (
                limits.min_temp_c,
                self.curve[1].temp_c.saturating_sub(2).max(limits.min_temp_c),
                limits.min_pct,
                self.curve[1].speed_pct.max(limits.min_pct),
            ),
            1 => (
                (self.curve[0].temp_c + 2).min(limits.max_temp_c),
                self.curve[2].temp_c.saturating_sub(2).max(limits.min_temp_c),
                self.curve[0].speed_pct.max(limits.min_pct),
                self.curve[2].speed_pct.min(limits.max_pct),
            ),
            _ => (
                (self.curve[1].temp_c + 2).min(limits.max_temp_c),
                limits.max_temp_c,
                self.curve[1].speed_pct.max(limits.min_pct),
                limits.max_pct,
            ),
        };

        self.curve[idx].temp_c = raw_temp.clamp(t_lo, t_hi.max(t_lo));
        self.curve[idx].speed_pct = raw_pct.clamp(s_lo, s_hi.max(s_lo));
    }

    fn oc_bounds(&self, field: OcField) -> (i32, i32) {
        let t = &self.snap.telemetry;
        match field {
            OcField::Core => (t.core_offset.min_mhz, t.core_offset.max_mhz),
            OcField::Mem => (t.mem_offset.min_mhz, t.mem_offset.max_mhz),
            OcField::Power => (t.power_limit.min_w as i32, t.power_limit.max_w as i32),
            OcField::Voltage => (0, 100),
            OcField::MaxClock => (0, 3500),
        }
    }

    fn oc_value(&self, field: OcField) -> i32 {
        match field {
            OcField::Core => self.core_offset,
            OcField::Mem => self.mem_offset,
            OcField::Power => self.power_limit_w as i32,
            OcField::Voltage => self.voltage_boost_pct as i32,
            OcField::MaxClock => self.max_core_clock_mhz as i32,
        }
    }

    fn is_oc_field_disabled(&self, field: OcField) -> bool {
        field == OcField::Voltage && self.max_core_clock_mhz > 0
    }

    fn set_oc_value(&mut self, field: OcField, val: i32, sync_buffer: bool) {
        let (lo, hi) = self.oc_bounds(field);
        let clamped = val.clamp(lo, hi.max(lo));
        match field {
            OcField::Core => self.core_offset = clamped,
            OcField::Mem => self.mem_offset = clamped,
            OcField::Power => self.power_limit_w = clamped.max(0) as u32,
            OcField::Voltage => self.voltage_boost_pct = clamped.clamp(0, 100) as u32,
            OcField::MaxClock => {
                self.max_core_clock_mhz = clamped.max(0) as u32;
                if self.max_core_clock_mhz > 0 && self.focused_input == Some(OcField::Voltage) {
                    self.focused_input = None;
                }
            }
        }
        if sync_buffer {
            self.input_buffers[field.idx()] = clamped.to_string();
        }
    }

    fn commit_focused_input(&mut self) {
        if let Some(field) = self.focused_input.take() {
            let txt = self.input_buffers[field.idx()].trim().to_string();
            if let Ok(v) = txt.parse::<i32>() {
                self.set_oc_value(field, v, true);
            } else {
                // Revert invalid/empty input back to current numeric value
                let cur = self.oc_value(field);
                self.input_buffers[field.idx()] = cur.to_string();
            }
        }
    }

    fn step_oc_field(&mut self, field: OcField, direction: i32) {
        if self.is_oc_field_disabled(field) || direction == 0 {
            return;
        }
        self.commit_focused_input();
        let dir = if direction > 0 { 1 } else { -1 };
        let cur = self.oc_value(field);
        let next = match field {
            OcField::Core => cur + dir * 5,
            OcField::Mem => cur + dir * 25,
            OcField::Power => cur + dir,
            OcField::Voltage => cur + dir * 5,
            OcField::MaxClock => {
                if cur == 0 && dir > 0 {
                    2700
                } else if cur <= 500 && dir < 0 {
                    0
                } else {
                    (cur + dir * 15).clamp(500, 3500)
                }
            }
        };
        self.set_oc_value(field, next, true);
    }

    fn update_dragged_slider(&mut self, field: OcField, pos: gpui::Point<Pixels>) {
        let bounds = self.slider_bounds[field.idx()].get();
        let w: f32 = bounds.size.width.into();
        if w <= 1.0 {
            return;
        }
        let lx: f32 = (pos.x - bounds.origin.x).into();
        let frac = (lx / w).clamp(0.0, 1.0);
        let (lo, hi) = self.oc_bounds(field);
        let raw = lo as f32 + frac * (hi - lo) as f32;
        let step = match field {
            OcField::Core => 5.0,
            OcField::Mem => 25.0,
            OcField::Power => 1.0,
            OcField::Voltage => 5.0,
            OcField::MaxClock => 15.0,
        };
        let snapped = ((raw / step).round() * step) as i32;
        self.set_oc_value(field, snapped, true);
    }

    fn update_dragged_vf_cap(&mut self, pos: gpui::Point<Pixels>) {
        let bounds = self.vf_plot_bounds.get();
        let w: f32 = bounds.size.width.into();
        if w <= 1.0 {
            return;
        }
        let lx: f32 = (pos.x - bounds.origin.x).into();
        let frac = (lx / w).clamp(0.0, 1.0);
        if frac >= 0.985 {
            // Dragging all the way to the right edge unlocks the Max Clock Cap
            self.set_oc_value(OcField::MaxClock, 0, true);
            return;
        }
        let raw_clk = VF_MIN_CLK + frac * (VF_MAX_CLK - VF_MIN_CLK);
        let snapped = (((raw_clk / 15.0).round() * 15.0) as i32).clamp(500, 3480);
        self.set_oc_value(OcField::MaxClock, snapped, true);
    }

    fn start_vf_drag(&mut self, pos: gpui::Point<Pixels>) {
        let bounds = self.vf_plot_bounds.get();
        let w: f32 = bounds.size.width.into();
        if w <= 1.0 {
            return;
        }
        let lx: f32 = (pos.x - bounds.origin.x).into();
        if self.max_core_clock_mhz > 0 {
            let cap_x = ((self.max_core_clock_mhz as f32 - VF_MIN_CLK)
                / (VF_MAX_CLK - VF_MIN_CLK))
                .clamp(0.0, 1.0)
                * w;
            if lx >= cap_x - 14.0 {
                self.vf_drag = Some(VfDragMode::Cap);
                self.update_dragged_vf_cap(pos);
                return;
            }
        } else if lx >= w - 20.0 {
            self.vf_drag = Some(VfDragMode::Cap);
            self.update_dragged_vf_cap(pos);
            return;
        }
        self.vf_drag = Some(VfDragMode::Curve {
            start_x: lx,
            start_core_offset: self.core_offset,
        });
    }

    fn update_vf_drag(&mut self, pos: gpui::Point<Pixels>) {
        let Some(mode) = self.vf_drag else {
            return;
        };
        match mode {
            VfDragMode::Cap => self.update_dragged_vf_cap(pos),
            VfDragMode::Curve {
                start_x,
                start_core_offset,
            } => {
                let bounds = self.vf_plot_bounds.get();
                let w: f32 = bounds.size.width.into();
                if w <= 1.0 {
                    return;
                }
                let lx: f32 = (pos.x - bounds.origin.x).into();
                let delta_mhz = ((lx - start_x) / w) * (VF_MAX_CLK - VF_MIN_CLK);
                let raw = start_core_offset as f32 + delta_mhz;
                let snapped = ((raw / 5.0).round() * 5.0) as i32;
                self.set_oc_value(OcField::Core, snapped, true);
            }
        }
    }

    fn handle_key_down(
        &mut self,
        ev: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = ev.keystroke.key.as_str();
        let ctrl = ev.keystroke.modifiers.control;

        // Preset Save name entry takes priority when open and no OC numeric field is focused
        if self.focused_input.is_none() && self.preset_panel == Some(PresetPanel::Save) {
            if ctrl && key.eq_ignore_ascii_case("a") {
                self.preset_name_input.clear();
                cx.notify();
                return;
            }
            match key {
                "enter" => {
                    self.confirm_save_named_preset(cx);
                    return;
                }
                "escape" => {
                    self.preset_panel = None;
                    cx.notify();
                    return;
                }
                "backspace" => {
                    self.preset_name_input.pop();
                    cx.notify();
                    return;
                }
                "space" => {
                    if self.preset_name_input.len() < 32 {
                        self.preset_name_input.push(' ');
                        cx.notify();
                    }
                    return;
                }
                _ => {
                    let ch = ev
                        .keystroke
                        .key_char
                        .as_deref()
                        .and_then(|s| s.chars().next())
                        .or_else(|| if key.len() == 1 { key.chars().next() } else { None });
                    if let Some(c) = ch {
                        if (c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ' ')
                            && self.preset_name_input.len() < 32
                        {
                            self.preset_name_input.push(c);
                            cx.notify();
                        }
                    }
                    return;
                }
            }
        }

        let Some(field) = self.focused_input else {
            return;
        };

        if ctrl && key.eq_ignore_ascii_case("a") {
            self.input_buffers[field.idx()].clear();
            cx.notify();
            return;
        }

        match key {
            "enter" => {
                self.commit_focused_input();
                cx.notify();
            }
            "tab" => {
                self.commit_focused_input();
                let mut next = field.next();
                if self.is_oc_field_disabled(next) {
                    next = next.next();
                }
                self.focused_input = Some(next);
                self.input_buffers[next.idx()] = self.oc_value(next).to_string();
                cx.notify();
            }
            "escape" => {
                let cur = self.oc_value(field);
                self.input_buffers[field.idx()] = cur.to_string();
                self.focused_input = None;
                cx.notify();
            }
            "backspace" => {
                let buf = &mut self.input_buffers[field.idx()];
                buf.pop();
                if let Ok(v) = buf.parse::<i32>() {
                    self.set_oc_value(field, v, false);
                }
                cx.notify();
            }
            _ => {
                // Accept digits and leading '-' (or '+' ignored) via key_char or key
                let ch = ev
                    .keystroke
                    .key_char
                    .as_deref()
                    .and_then(|s| s.chars().next())
                    .or_else(|| if key.len() == 1 { key.chars().next() } else { None });
                if let Some(c) = ch {
                    let buf = &mut self.input_buffers[field.idx()];
                    let accept = (c.is_ascii_digit() && buf.len() < 6)
                        || (c == '-' && field.allow_negative() && buf.is_empty());
                    if accept {
                        buf.push(c);
                        if let Ok(v) = buf.parse::<i32>() {
                            self.set_oc_value(field, v, false);
                        }
                        cx.notify();
                    }
                }
            }
        }
    }

    fn build_current_profile(&self) -> Profile {
        let fan_mode = match self.fan_tab {
            FanTab::Firmware => SavedFanMode::Firmware,
            FanTab::Auto => SavedFanMode::Auto,
            FanTab::Manual => SavedFanMode::Manual,
        };
        Profile {
            core_offset_mhz: self.core_offset,
            mem_offset_mhz: self.mem_offset,
            power_limit_w: Some(self.power_limit_w),
            voltage_boost_pct: self.voltage_boost_pct,
            max_core_clock_mhz: self.max_core_clock_mhz,
            fan_mode: Some(fan_mode),
            firmware_fan_curve: Some(self.curve),
            manual_fan_pct: Some(self.manual_fan_pct),
            fps_limit: self.fps_limit,
            low_latency: self.low_latency,
            overlay_enabled: self.overlay_running,
        }
    }

    fn autosave_default_profile(&self) -> Option<String> {
        let p = self.build_current_profile();
        match profile::save_profile("default", &p) {
            Ok(_) => {
                if self.startup_enabled {
                    Some(" (saved to startup profile)".to_string())
                } else {
                    Some(" (saved)".to_string())
                }
            }
            Err(e) => Some(format!(" (profile save failed: {e})")),
        }
    }

    fn apply_oc(&mut self, cx: &mut Context<Self>) {
        self.commit_focused_input();
        // Cancel any pending post-reset stock capture if user applies new settings before it settles
        self.stock_capture_settle_ticks = None;
        let effective_vb = if self.max_core_clock_mhz > 0 {
            0
        } else {
            self.voltage_boost_pct
        };
        let res = {
            let gpu = self.gpu.lock().unwrap();
            let mut r = gpu.set_core_offset(self.core_offset);
            if r.is_ok() {
                r = gpu.set_mem_offset(self.mem_offset);
            }
            if r.is_ok() && self.power_limit_w > 0 {
                r = gpu.set_power_limit_w(self.power_limit_w);
            }
            if r.is_ok() {
                let _ = gpu.set_core_voltage_boost_pct(effective_vb);
                r = gpu.set_max_core_clock(self.max_core_clock_mhz);
            }
            r
        };
        match res {
            Ok(()) => {
                self.active_max_core_clock_mhz = self.max_core_clock_mhz;
                let _ = fallback::clear_fallback();
                let suffix = self.autosave_default_profile().unwrap_or_default();
                let cap_txt = if self.max_core_clock_mhz == 0 {
                    "Unlocked".to_string()
                } else {
                    format!("{} MHz", self.max_core_clock_mhz)
                };
                self.set_ok(
                    format!(
                        "Applied OC: Core {:+} MHz, Mem {:+} MHz, Power {} W, Voltage +{}%, Cap {cap_txt}{suffix}",
                        self.core_offset,
                        self.mem_offset,
                        self.power_limit_w,
                        effective_vb
                    ),
                    cx,
                );
            }
            Err(e) => self.set_err(format!("OC error: {e}"), cx),
        }
    }

    fn reset_oc(&mut self, cx: &mut Context<Self>) {
        let def_w = self.snap.telemetry.power_limit.default_w;
        self.set_oc_value(OcField::Core, 0, true);
        self.set_oc_value(OcField::Mem, 0, true);
        self.set_oc_value(OcField::Voltage, 0, true);
        self.set_oc_value(OcField::MaxClock, 0, true);
        if def_w > 0 {
            self.set_oc_value(OcField::Power, def_w as i32, true);
        }
        self.apply_oc(cx);
        // Wait 2s for stock clocks/power to settle, then grab one stock efficiency baseline sample
        self.stock_efficiency = None;
        self.stock_capture_settle_ticks = Some(2);
        cx.notify();
    }

    fn toggle_autotune(&mut self, cx: &mut Context<Self>) {
        if self.autotune_running {
            self.autotune_cancel.store(true, Ordering::SeqCst);
            self.autotune_status = "Stopping after current step…".to_string();
            cx.notify();
            return;
        }

        self.commit_focused_input();
        let mut cfg = AutoTuneConfig::default();
        cfg.target = self.autotune_target;
        cfg.voltage_boost_pct = self.voltage_boost_pct;

        if !cfg.furmark_path.is_file() {
            self.set_err(
                "FurMark 2 not found. Install Geeks3D FurMark 2, add furmark.exe to PATH, or set FURMARK_PATH.",
                cx,
            );
            return;
        }
        if !self.snap.is_admin {
            self.set_err(
                "Auto-Tune requires Administrator privileges to adjust clocks.",
                cx,
            );
            return;
        }

        self.autotune_running = true;
        self.autotune_cancel.store(false, Ordering::SeqCst);
        self.autotune_log.clear();
        self.autotune_status = format!(
            "Starting {} auto-tune (10s FurMark runs)…",
            self.autotune_target.label()
        );
        cx.notify();

        #[derive(Default)]
        struct SharedAutoTune {
            status: String,
            steps: Vec<StepResult>,
            done: Option<Result<AutoTuneSummary, String>>,
        }

        let shared = Arc::new(Mutex::new(SharedAutoTune::default()));
        let shared_bg = shared.clone();
        let gpu_bg = self.gpu.clone();
        let cancel_bg = self.autotune_cancel.clone();

        std::thread::spawn(move || {
            let res = autotune::run_autotune(gpu_bg, cfg, cancel_bg, |ev| {
                if let Ok(mut st) = shared_bg.lock() {
                    match ev {
                        AutoTuneEvent::Status(s) => st.status = s,
                        AutoTuneEvent::StepFinished(r) => st.steps.push(r),
                    }
                }
            });
            if let Ok(mut st) = shared_bg.lock() {
                st.done = Some(res.map_err(|e| e.to_string()));
            }
        });

        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(350))
                .await;
            let (status, steps, done) = {
                let Ok(mut st) = shared.lock() else { break };
                (st.status.clone(), st.steps.clone(), st.done.take())
            };

            let keep_going = this
                .update(cx, |view, cx| {
                    if !status.is_empty() {
                        view.autotune_status = status;
                    }
                    view.autotune_log = steps;
                    if let Some(done_res) = done {
                        view.autotune_running = false;
                        match done_res {
                            Ok(summary) => {
                                view.set_oc_value(OcField::Core, summary.stable_core_mhz, true);
                                view.set_oc_value(OcField::Mem, summary.stable_mem_mhz, true);
                                view.set_oc_value(
                                    OcField::Voltage,
                                    summary.voltage_boost_pct as i32,
                                    true,
                                );
                                view.set_oc_value(
                                    OcField::MaxClock,
                                    summary.max_core_clock_mhz as i32,
                                    true,
                                );
                                view.active_max_core_clock_mhz = summary.max_core_clock_mhz;
                                let suffix = view.autosave_default_profile().unwrap_or_default();
                                let tag = if summary.cancelled {
                                    "Auto-Tune stopped"
                                } else {
                                    "Auto-Tune complete"
                                };
                                let eff_extra = match (
                                    summary.baseline_power_w,
                                    summary.final_power_w,
                                ) {
                                    (Some(bw), Some(fw)) => {
                                        let saved = bw - fw;
                                        let p_pct = if bw > 0.1 { (saved / bw) * 100.0 } else { 0.0 };
                                        let fps_part = match (summary.baseline_fps, summary.final_fps)
                                        {
                                            (Some(bf), Some(ff)) if bf > 0 => {
                                                let f_pct = (ff as f32 / bf as f32) * 100.0;
                                                format!(" · FPS {bf}→{ff} ({f_pct:.0}%)")
                                            }
                                            _ => String::new(),
                                        };
                                        format!(
                                            " · Power {:.0}W→{:.0}W (-{:.0}W / -{:.0}%){fps_part}",
                                            bw, fw, saved, p_pct
                                        )
                                    }
                                    _ => String::new(),
                                };
                                let cap_extra = if summary.max_core_clock_mhz > 0 {
                                    format!(" · Cap {} MHz", summary.max_core_clock_mhz)
                                } else {
                                    String::new()
                                };
                                let msg = format!(
                                    "{tag}: Core {:+} MHz, Mem {:+} MHz{cap_extra}{eff_extra}{suffix}",
                                    summary.stable_core_mhz,
                                    summary.stable_mem_mhz
                                );
                                view.autotune_status = msg.clone();
                                view.set_ok(msg, cx);
                            }
                            Err(e) => {
                                view.autotune_status = format!("Auto-Tune error: {e}");
                                view.set_err(format!("Auto-Tune error: {e}"), cx);
                            }
                        }
                        return false;
                    }
                    cx.notify();
                    true
                })
                .unwrap_or(false);

            if !keep_going {
                break;
            }
        })
        .detach();
    }

    fn apply_fan(&mut self, cx: &mut Context<Self>) {
        let res = {
            let gpu = self.gpu.lock().unwrap();
            match self.fan_tab {
                FanTab::Firmware => gpu.set_firmware_fan_curve(self.curve),
                FanTab::Auto => gpu.set_fans_auto(),
                FanTab::Manual => gpu.set_fans_manual(self.manual_fan_pct),
            }
        };
        match res {
            Ok(()) => {
                let suffix = self.autosave_default_profile().unwrap_or_default();
                let msg = match self.fan_tab {
                    FanTab::Firmware => format!(
                        "Uploaded firmware fan curve: {}°C:{}% -> {}°C:{}% -> {}°C:{}%{suffix}",
                        self.curve[0].temp_c,
                        self.curve[0].speed_pct,
                        self.curve[1].temp_c,
                        self.curve[1].speed_pct,
                        self.curve[2].temp_c,
                        self.curve[2].speed_pct
                    ),
                    FanTab::Auto => format!("Switched fans to Auto / firmware mode.{suffix}"),
                    FanTab::Manual => format!("Set fans to Manual {}%.{suffix}", self.manual_fan_pct),
                };
                self.set_ok(msg, cx);
            }
            Err(e) => self.set_err(format!("Fan error: {e}"), cx),
        }
    }

    fn restore_factory_curve(&mut self, cx: &mut Context<Self>) {
        let Some(mut factory) = profile::load_factory_backup() else {
            self.set_err("No factory firmware curve backup found.", cx);
            return;
        };
        let limits = self.snap.fan_limits;
        for pt in &mut factory {
            pt.speed_pct = pt.speed_pct.clamp(limits.min_pct, limits.max_pct);
        }
        self.curve = factory;
        self.fan_tab = FanTab::Firmware;
        self.apply_fan(cx);
    }

    fn apply_fps(&mut self, cx: &mut Context<Self>) {
        let res = {
            let gpu = self.gpu.lock().unwrap();
            gpu.set_fps_and_low_latency(self.fps_limit, self.low_latency)
        };
        let fps_txt = if self.fps_limit == 0 {
            "Off".to_string()
        } else {
            format!("{} FPS", self.fps_limit)
        };
        match res {
            Ok(()) => {
                self.snap.fps_limit = self.fps_limit;
                self.snap.low_latency = self.low_latency;
                let suffix = self.autosave_default_profile().unwrap_or_default();
                self.set_ok(
                    format!(
                        "Applied global driver FPS cap: {fps_txt}, Low Latency: {}{suffix}",
                        self.low_latency.label()
                    ),
                    cx,
                );
            }
            Err(e) => self.set_err(format!("FPS limiter error: {e}"), cx),
        }
    }

    fn toggle_overlay(&mut self, cx: &mut Context<Self>) {
        if OverlaySingletonGuard::is_running() {
            if tray::request_running_overlay_exit() {
                self.overlay_running = false;
                self.overlay_visible = false;
                let suffix = self.autosave_default_profile().unwrap_or_default();
                self.set_ok(format!("Stopped overlay process.{suffix}"), cx);
            } else {
                self.set_err(
                    "Overlay is running in another process — right-click its tray icon to Exit.",
                    cx,
                );
            }
        } else {
            let gpu_index = self.gpu.lock().unwrap().gpu_index();
            match overlay::spawn_overlay_if_not_running(Some(gpu_index), false) {
                Ok(_) => {
                    self.overlay_running = true;
                    self.overlay_visible = !self.overlay_settings.hide_on_desktop;
                    let suffix = self.autosave_default_profile().unwrap_or_default();
                    self.set_ok(
                        format!(
                            "Started overlay process (tray icon active · Ctrl+Shift+O to toggle).{suffix}"
                        ),
                        cx,
                    );
                }
                Err(e) => self.set_err(format!("Failed to start overlay: {e}"), cx),
            }
        }
    }

    fn toggle_overlay_visibility(&mut self, cx: &mut Context<Self>) {
        if OverlaySingletonGuard::is_running() {
            if let Some(visible) = tray::request_running_overlay_toggle() {
                self.overlay_running = true;
                self.overlay_visible = visible;
                let state = if visible { "shown" } else { "hidden" };
                self.set_ok(format!("Overlay {state} (Ctrl+Shift+O)."), cx);
            } else {
                self.set_err(
                    "Could not reach overlay window — use Ctrl+Shift+O or the tray icon.",
                    cx,
                );
            }
        } else {
            self.toggle_overlay(cx);
        }
    }

    fn update_overlay_settings(&mut self, next: OverlaySettings, cx: &mut Context<Self>) {
        self.overlay_settings = next;
        match profile::save_overlay_settings(&next) {
            Ok(_) => {
                let reloaded = tray::request_running_overlay_reload();
                let live_note = if reloaded { " · updated live" } else { "" };
                let desktop_note = if next.hide_on_desktop {
                    " · Hide on desktop"
                } else {
                    ""
                };
                self.set_ok(
                    format!(
                        "Overlay saved: {} · {}%{desktop_note}{live_note}",
                        next.position.label(),
                        next.scale_pct
                    ),
                    cx,
                );
            }
            Err(e) => self.set_err(format!("Failed to save overlay settings: {e}"), cx),
        }
    }

    fn toggle_startup(&mut self, cx: &mut Context<Self>) {
        self.commit_focused_input();
        if self.startup_enabled {
            match startup::disable() {
                Ok(msg) => {
                    self.startup_enabled = false;
                    self.set_ok(msg, cx);
                }
                Err(e) => self.set_err(format!("{e}"), cx),
            }
        } else {
            let p = self.build_current_profile();
            if let Err(e) = profile::save_profile("default", &p) {
                self.set_err(format!("Failed to save profile for startup: {e}"), cx);
                return;
            }
            match startup::enable("default") {
                Ok(msg) => {
                    self.startup_enabled = true;
                    self.set_ok(format!("Saved profile & {msg}"), cx);
                }
                Err(e) => self.set_err(format!("{e}"), cx),
            }
        }
    }

    fn open_save_preset_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_focused_input();
        if self.preset_panel == Some(PresetPanel::Save) {
            self.preset_panel = None;
        } else {
            self.saved_presets = profile::list_named_presets();
            if self.preset_name_input.trim().is_empty() {
                if let Some(ref cur) = self.active_preset_name {
                    self.preset_name_input = cur.clone();
                }
            }
            self.preset_panel = Some(PresetPanel::Save);
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    fn open_load_preset_panel(&mut self, cx: &mut Context<Self>) {
        self.commit_focused_input();
        if self.preset_panel == Some(PresetPanel::Load) {
            self.preset_panel = None;
        } else {
            self.saved_presets = profile::list_named_presets();
            self.preset_panel = Some(PresetPanel::Load);
        }
        cx.notify();
    }

    fn confirm_save_named_preset(&mut self, cx: &mut Context<Self>) {
        self.commit_focused_input();
        let name = profile::sanitize_preset_name(&self.preset_name_input);
        if name.is_empty() {
            self.set_err("Enter a preset name (letters, numbers, - or _).", cx);
            return;
        }
        if name.eq_ignore_ascii_case("default")
            || name.eq_ignore_ascii_case("factory_curve")
            || name.eq_ignore_ascii_case("autotune_state")
            || name.eq_ignore_ascii_case("overlay_settings")
            || name.eq_ignore_ascii_case("apply_guard")
        {
            self.set_err(
                format!("'{name}' is a reserved name — choose another preset name."),
                cx,
            );
            return;
        }
        let existed = self
            .saved_presets
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&name));
        let p = self.build_current_profile();
        match profile::save_profile(&name, &p) {
            Ok(_) => {
                self.saved_presets = profile::list_named_presets();
                self.active_preset_name = Some(name.clone());
                self.preset_name_input = name.clone();
                self.preset_panel = None;
                let verb = if existed { "Overwrote" } else { "Saved" };
                self.set_ok(format!("{verb} preset '{name}'."), cx);
            }
            Err(e) => self.set_err(format!("Save preset error: {e}"), cx),
        }
    }

    fn load_named_preset(&mut self, name: &str, cx: &mut Context<Self>) {
        match profile::load_profile(name) {
            Ok(p) => {
                let limits = self.snap.fan_limits;
                self.set_oc_value(OcField::Core, p.core_offset_mhz, true);
                self.set_oc_value(OcField::Mem, p.mem_offset_mhz, true);
                if let Some(w) = p.power_limit_w {
                    if w > 0 {
                        self.set_oc_value(OcField::Power, w as i32, true);
                    }
                }
                self.set_oc_value(OcField::Voltage, p.voltage_boost_pct as i32, true);
                self.set_oc_value(OcField::MaxClock, p.max_core_clock_mhz as i32, true);
                if let Some(mut c) = p.firmware_fan_curve {
                    for pt in &mut c {
                        pt.speed_pct = pt.speed_pct.clamp(limits.min_pct, limits.max_pct);
                        pt.temp_c = pt.temp_c.clamp(limits.min_temp_c, limits.max_temp_c);
                    }
                    self.curve = c;
                }
                if let Some(pct) = p.manual_fan_pct {
                    self.manual_fan_pct = pct.clamp(limits.min_pct, limits.max_pct);
                }
                self.fan_tab = match p.effective_fan_mode() {
                    SavedFanMode::Firmware => FanTab::Firmware,
                    SavedFanMode::Auto => FanTab::Auto,
                    SavedFanMode::Manual => FanTab::Manual,
                };
                self.fps_limit = p.fps_limit;
                self.low_latency = p.low_latency;
                self.stock_capture_settle_ticks = None;
                let errs = profile::apply_profile(&self.gpu.lock().unwrap(), &p);
                if !errs.iter().any(|e| e.starts_with("Max clock cap:")) {
                    self.active_max_core_clock_mhz = self.max_core_clock_mhz;
                }
                if !errs.iter().any(|e| e.starts_with("FPS/Low Latency:")) {
                    self.snap.fps_limit = self.fps_limit;
                    self.snap.low_latency = self.low_latency;
                }
                if p.overlay_enabled {
                    self.overlay_running = true;
                }
                // Keep default startup profile synced with the newly loaded preset
                let _ = profile::save_profile("default", &p);
                let _ = fallback::clear_fallback();
                self.active_preset_name = Some(name.to_string());
                self.preset_name_input = name.to_string();
                self.preset_panel = None;
                if errs.is_empty() {
                    self.set_ok(format!("Loaded & applied preset '{name}'."), cx);
                } else {
                    self.set_err(
                        format!("Preset '{name}' partial apply: {}", errs.join(" | ")),
                        cx,
                    );
                }
            }
            Err(e) => self.set_err(format!("{e}"), cx),
        }
    }

    fn delete_named_preset(&mut self, name: &str, cx: &mut Context<Self>) {
        match profile::delete_profile(name) {
            Ok(()) => {
                self.saved_presets = profile::list_named_presets();
                if self.active_preset_name.as_deref() == Some(name) {
                    self.active_preset_name = None;
                }
                self.set_ok(format!("Deleted preset '{name}'."), cx);
            }
            Err(e) => self.set_err(format!("Delete preset error: {e}"), cx),
        }
    }

    fn render_telemetry_pill(&self, label: &str, value: String) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(8.0))
            .bg(rgb(BG_CARD))
            .border_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .text_xs()
                    .whitespace_nowrap()
                    .text_color(rgb(TEXT_MUTED))
                    .child(label.to_string()),
            )
            .child(
                div()
                    .text_sm()
                    .whitespace_nowrap()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(rgb(TEXT_PRIMARY))
                    .child(value),
            )
    }

    fn small_btn(
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        active: bool,
        on_click: impl Fn(&mut Self, &gpui::ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let bg = if active { ACCENT_SUBTLE_BG } else { BG_ELEVATED };
        let hover_bg = if active {
            ACCENT_SUBTLE_HOVER
        } else {
            BG_ELEVATED_HOVER
        };
        let active_bg = if active { ACCENT_SUBTLE_BG } else { BG_ELEVATED_ACTIVE };
        let border = if active { ACCENT } else { BORDER };
        let fg = if active { ACCENT_TEXT } else { TEXT_PRIMARY };
        div()
            .id(id)
            .px(px(9.0))
            .py(px(4.0))
            .rounded(px(6.0))
            .bg(rgb(bg))
            .border_1()
            .border_color(rgb(border))
            .hover(move |s| s.bg(rgb(hover_bg)))
            .active(move |s| s.bg(rgb(active_bg)).border_color(rgb(ACCENT)))
            .cursor_pointer()
            .text_xs()
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(rgb(fg))
            .on_click(cx.listener(on_click))
            .child(label.into())
    }

    fn toggle_switch(
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        checked: bool,
        on_click: impl Fn(&mut Self, &gpui::ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let track_bg = if checked { ACCENT } else { SWITCH_OFF_BG };
        let track_hover = if checked {
            ACCENT_HOVER
        } else {
            SWITCH_OFF_HOVER
        };
        let thumb_color = if checked {
            SWITCH_THUMB_ON
        } else {
            SWITCH_THUMB_OFF
        };
        let label_color = if checked { TEXT_PRIMARY } else { TEXT_MUTED };
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(7.0))
            .px(px(8.0))
            .py(px(4.0))
            .rounded(px(6.0))
            .bg(rgb(BG_CARD))
            .border_1()
            .border_color(rgb(BORDER))
            .hover(|s| s.bg(rgb(BG_ELEVATED)))
            .cursor_pointer()
            .on_click(cx.listener(on_click))
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(rgb(label_color))
                    .child(label.into()),
            )
            .child(
                div()
                    .w(px(30.0))
                    .h(px(16.0))
                    .px(px(2.0))
                    .rounded_full()
                    .bg(rgb(track_bg))
                    .hover(move |s| s.bg(rgb(track_hover)))
                    .flex()
                    .items_center()
                    .when(checked, |el| el.justify_end())
                    .when(!checked, |el| el.justify_start())
                    .child(
                        div()
                            .w(px(12.0))
                            .h(px(12.0))
                            .rounded_full()
                            .bg(rgb(thumb_color)),
                    ),
            )
    }

    fn step_btn(
        &self,
        id: &'static str,
        label: &'static str,
        on_click: impl Fn(&mut Self, &gpui::ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let flashed = self.button_flashes.contains_key(id);
        let (bg, border, fg) = if flashed {
            (ACCENT, 0xffffff, 0x0b0e13)
        } else {
            (BG_ELEVATED, BORDER, TEXT_PRIMARY)
        };
        div()
            .id(id)
            .px(px(9.0))
            .py(px(4.0))
            .rounded(px(6.0))
            .bg(rgb(bg))
            .border_1()
            .border_color(rgb(border))
            .hover(move |s| {
                if flashed {
                    s.bg(rgb(ACCENT_HOVER))
                } else {
                    s.bg(rgb(BG_ELEVATED_HOVER))
                }
            })
            .active(|s| s.bg(rgb(BG_ELEVATED_ACTIVE)).border_color(rgb(ACCENT)))
            .cursor_pointer()
            .text_xs()
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(rgb(fg))
            .on_click(cx.listener(move |this, ev, window, cx| {
                on_click(this, ev, window, cx);
                this.trigger_button_flash(id, false, 0, cx);
            }))
            .child(label)
    }

    fn action_btn(
        &self,
        id: &'static str,
        label: &'static str,
        confirmed_label: &'static str,
        on_click: impl Fn(&mut Self, &gpui::ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let flash = self.button_flashes.get(id).copied();
        let (bg, hover_bg, border, fg, text) = match flash {
            None => (BG_ELEVATED, BG_ELEVATED_HOVER, BORDER, TEXT_PRIMARY, label),
            Some(ButtonFlash {
                stage: FlashStage::Pulse,
                is_err: false,
                ..
            }) => (ACCENT, ACCENT_HOVER, 0xffffff, 0x0b0e13, confirmed_label),
            Some(ButtonFlash {
                stage: FlashStage::Confirm,
                is_err: false,
                ..
            }) => (
                CONFIRM_BG,
                CONFIRM_BG,
                CONFIRM_BORDER,
                CONFIRM_TEXT,
                confirmed_label,
            ),
            Some(ButtonFlash {
                stage: FlashStage::Pulse,
                is_err: true,
                ..
            }) => (DANGER, DANGER, 0xffffff, 0xffffff, "✕ Failed"),
            Some(ButtonFlash {
                stage: FlashStage::Confirm,
                is_err: true,
                ..
            }) => (
                DANGER_BG,
                DANGER_BG,
                DANGER_BORDER,
                DANGER_TEXT,
                "✕ Failed",
            ),
        };
        div()
            .id(id)
            .px(px(9.0))
            .py(px(4.0))
            .rounded(px(6.0))
            .bg(rgb(bg))
            .border_1()
            .border_color(rgb(border))
            .hover(move |s| s.bg(rgb(hover_bg)))
            .active(|s| s.bg(rgb(BG_ELEVATED_ACTIVE)).border_color(rgb(ACCENT)))
            .cursor_pointer()
            .text_xs()
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(rgb(fg))
            .on_click(cx.listener(move |this, ev, window, cx| {
                on_click(this, ev, window, cx);
                let is_err = this.status_is_err;
                this.trigger_button_flash(id, is_err, 760, cx);
            }))
            .child(text)
    }

    fn primary_btn(
        &self,
        id: &'static str,
        label: &'static str,
        confirmed_label: &'static str,
        on_click: impl Fn(&mut Self, &gpui::ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let flash = self.button_flashes.get(id).copied();
        let (bg, hover_bg, border, fg, text) = match flash {
            None => (ACCENT, ACCENT_HOVER, ACCENT, 0x0b0e13, label),
            Some(ButtonFlash {
                stage: FlashStage::Pulse,
                is_err: false,
                ..
            }) => (
                ACCENT_FLASH,
                ACCENT_FLASH,
                0xffffff,
                0x0b0e13,
                confirmed_label,
            ),
            Some(ButtonFlash {
                stage: FlashStage::Confirm,
                is_err: false,
                ..
            }) => (
                CONFIRM_BG,
                CONFIRM_BG,
                CONFIRM_BORDER,
                CONFIRM_TEXT,
                confirmed_label,
            ),
            Some(ButtonFlash {
                stage: FlashStage::Pulse,
                is_err: true,
                ..
            }) => (DANGER, DANGER, 0xffffff, 0xffffff, "✕ Failed"),
            Some(ButtonFlash {
                stage: FlashStage::Confirm,
                is_err: true,
                ..
            }) => (
                DANGER_BG,
                DANGER_BG,
                DANGER_BORDER,
                DANGER_TEXT,
                "✕ Failed",
            ),
        };
        div()
            .id(id)
            .px(px(14.0))
            .py(px(6.0))
            .rounded(px(7.0))
            .bg(rgb(bg))
            .border_1()
            .border_color(rgb(border))
            .hover(move |s| s.bg(rgb(hover_bg)))
            .active(|s| s.bg(rgb(ACCENT_ACTIVE)).border_color(rgb(0xd9ff80)))
            .cursor_pointer()
            .text_xs()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(rgb(fg))
            .on_click(cx.listener(move |this, ev, window, cx| {
                on_click(this, ev, window, cx);
                let is_err = this.status_is_err;
                this.trigger_button_flash(id, is_err, 760, cx);
            }))
            .child(text)
    }

    fn render_oc_slider_row(
        &self,
        field: OcField,
        label: &str,
        unit: &str,
        active_val: i32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (lo, hi) = self.oc_bounds(field);
        let span = (hi - lo).max(1) as f32;
        let val = self.oc_value(field);
        let frac = ((val - lo) as f32 / span).clamp(0.0, 1.0);
        let zero_frac = if lo < 0 && hi > 0 {
            Some(((0 - lo) as f32 / span).clamp(0.0, 1.0))
        } else {
            None
        };

        let disabled = self.is_oc_field_disabled(field);
        let is_dragging = !disabled && self.dragging_slider == Some(field);
        let is_focused = !disabled && self.focused_input == Some(field);
        let bounds_cell = self.slider_bounds[field.idx()].clone();

        let track_id = match field {
            OcField::Core => "slider-core",
            OcField::Mem => "slider-mem",
            OcField::Power => "slider-power",
            OcField::Voltage => "slider-voltage",
            OcField::MaxClock => "slider-maxclock",
        };
        let input_id = match field {
            OcField::Core => "input-core",
            OcField::Mem => "input-mem",
            OcField::Power => "input-power",
            OcField::Voltage => "input-voltage",
            OcField::MaxClock => "input-maxclock",
        };

        let slider_canvas = canvas(
            move |bounds, _, _| {
                bounds_cell.set(bounds);
                bounds
            },
            move |bounds, _, window, _| {
                let ox: f32 = bounds.origin.x.into();
                let oy: f32 = bounds.origin.y.into();
                let w: f32 = bounds.size.width.into();
                let h: f32 = bounds.size.height.into();
                if w <= 1.0 || h <= 1.0 {
                    return;
                }

                let track_h = 6.0f32;
                let track_y = oy + (h - track_h) * 0.5;

                // Base track
                window.paint_quad(fill(
                    Bounds::new(point(px(ox), px(track_y)), size(px(w), px(track_h))),
                    rgb(BG_WINDOW),
                ));

                // Active fill (from zero mark if signed, else from left)
                let thumb_x = ox + frac * w;
                let (fill_x, fill_w) = if let Some(zf) = zero_frac {
                    let zx = ox + zf * w;
                    if thumb_x >= zx {
                        (zx, (thumb_x - zx).max(0.0))
                    } else {
                        (thumb_x, (zx - thumb_x).max(0.0))
                    }
                } else {
                    (ox, (thumb_x - ox).max(0.0))
                };
                if fill_w > 0.5 {
                    window.paint_quad(fill(
                        Bounds::new(point(px(fill_x), px(track_y)), size(px(fill_w), px(track_h))),
                        if disabled { rgb(BORDER) } else { rgb(ACCENT) },
                    ));
                }

                // Zero tick mark for signed sliders
                if let Some(zf) = zero_frac {
                    let zx = ox + zf * w;
                    window.paint_quad(fill(
                        Bounds::new(point(px(zx - 1.0), px(track_y - 3.0)), size(px(2.0), px(track_h + 6.0))),
                        rgba(0x8b95a7aa),
                    ));
                }

                // Circular thumb
                let thumb_r = if is_dragging { 8.0 } else { 7.0 };
                let thumb_cx = thumb_x.clamp(ox + thumb_r, ox + w - thumb_r);
                let thumb_cy = oy + h * 0.5;
                window.paint_quad(fill(
                    Bounds::new(
                        point(px(thumb_cx - thumb_r), px(thumb_cy - thumb_r)),
                        size(px(thumb_r * 2.0), px(thumb_r * 2.0)),
                    ),
                    if disabled {
                        rgb(0x4b5563)
                    } else if is_dragging {
                        rgb(0xffffff)
                    } else {
                        rgb(ACCENT)
                    },
                ));
            },
        )
        .size_full();

        let active_str = if field == OcField::MaxClock && active_val == 0 {
            "active: Off".to_string()
        } else if field.allow_negative() {
            format!("active: {active_val:+} {unit}")
        } else {
            format!("active: {active_val} {unit}")
        };
        let hint_str = if disabled {
            "disabled while Max Clock Cap is active"
        } else {
            match field {
                OcField::Core => "↑ faster per mV (OC / deeper UV)",
                OcField::Mem => "VRAM speed offset",
                OcField::Power => "max watts & heat cap",
                OcField::Voltage => "extra peak mV (0% for UV)",
                OcField::MaxClock => "0 = Off · caps peak mV with +Core",
            }
        };

        let display_text = if disabled {
            "—".to_string()
        } else if is_focused {
            format!("{}|", self.input_buffers[field.idx()])
        } else if field.allow_negative() && val > 0 {
            format!("+{val}")
        } else {
            format!("{val}")
        };

        let input_border = if is_focused { ACCENT } else { BORDER };
        let label_color = if disabled { TEXT_MUTED } else { TEXT_PRIMARY };
        let input_bg = if disabled { BG_CARD } else { BG_WINDOW };
        let input_text_color = if disabled { TEXT_MUTED } else { TEXT_PRIMARY };

        div()
            .flex()
            .items_center()
            .gap(px(12.0))
            // Label + plain-English hint + active
            .child(
                div()
                    .w(px(210.0))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(label_color))
                                    .child(label.to_string()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(active_str),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .child(hint_str),
                    ),
            )
            // Draggable slider track
            .child(
                div()
                    .id(track_id)
                    .flex_1()
                    .h(px(24.0))
                    .when(!disabled, |el| el.cursor_pointer())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            if this.is_oc_field_disabled(field) {
                                return;
                            }
                            this.commit_focused_input();
                            this.dragging_slider = Some(field);
                            this.update_dragged_slider(field, ev.position);
                            cx.notify();
                        }),
                    )
                    .on_scroll(cx.listener(move |this, ev: &ScrollEvent, _, cx| {
                        if this.is_oc_field_disabled(field) {
                            return;
                        }
                        let dy: f32 = ev.delta.pixel_delta(px(16.0)).y.into();
                        if dy.abs() > 0.1 {
                            cx.stop_propagation();
                            this.step_oc_field(field, if dy > 0.0 { 1 } else { -1 });
                            cx.notify();
                        }
                    }))
                    .child(slider_canvas),
            )
            // Manual numeric entry field + unit
            .child(
                div()
                    .id(input_id)
                    .w(px(108.0))
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .bg(rgb(input_bg))
                    .border_1()
                    .border_color(rgb(input_border))
                    .flex()
                    .items_center()
                    .justify_between()
                    .when(!disabled, |el| el.cursor_text())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            if this.is_oc_field_disabled(field) {
                                return;
                            }
                            if this.focused_input != Some(field) {
                                this.commit_focused_input();
                                this.focused_input = Some(field);
                                this.input_buffers[field.idx()] = this.oc_value(field).to_string();
                            }
                            window.focus(&this.focus_handle, cx);
                            cx.notify();
                        }),
                    )
                    .on_scroll(cx.listener(move |this, ev: &ScrollEvent, _, cx| {
                        if this.is_oc_field_disabled(field) {
                            return;
                        }
                        let dy: f32 = ev.delta.pixel_delta(px(16.0)).y.into();
                        if dy.abs() > 0.1 {
                            cx.stop_propagation();
                            this.step_oc_field(field, if dy > 0.0 { 1 } else { -1 });
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(input_text_color))
                            .child(display_text),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .child(unit.to_string()),
                    ),
            )
    }

    fn render_fan_curve_grid(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let limits = self.snap.fan_limits;
        let curve = self.curve;
        let cur_temp = self.snap.telemetry.temp_c as f32;
        let plot_bounds_cell = self.plot_bounds.clone();

        // Vector canvas for grid lines, firmware min floor zone, live temp line, and curve polyline
        let graph_canvas = canvas(
            move |bounds, _, _| {
                plot_bounds_cell.set(bounds);
                bounds
            },
            move |bounds, _, window, _| {
                let ox: f32 = bounds.origin.x.into();
                let oy: f32 = bounds.origin.y.into();
                let w: f32 = bounds.size.width.into();
                let h: f32 = bounds.size.height.into();
                if w <= 1.0 || h <= 1.0 {
                    return;
                }

                let tx = |t: f32| {
                    let min_t = limits.min_temp_c as f32;
                    let max_t = limits.max_temp_c as f32;
                    ox + ((t - min_t) / (max_t - min_t)).clamp(0.0, 1.0) * w
                };
                let py = |pct: f32| oy + (1.0 - (pct / 100.0).clamp(0.0, 1.0)) * h;

                // 1. Shaded firmware minimum floor zone (0% .. min_pct)
                let floor_y = py(limits.min_pct as f32);
                let floor_h = (oy + h - floor_y).max(0.0);
                if floor_h > 0.0 {
                    window.paint_quad(fill(
                        Bounds::new(point(px(ox), px(floor_y)), size(px(w), px(floor_h))),
                        rgba(0xf59e0b1a),
                    ));
                    // Floor limit horizontal line
                    let mut fl = PathBuilder::stroke(px(1.0));
                    fl.move_to(point(px(ox), px(floor_y)));
                    fl.line_to(point(px(ox + w), px(floor_y)));
                    if let Ok(path) = fl.build() {
                        window.paint_path(path, rgba(0xf59e0b88));
                    }
                }

                // 2. Horizontal grid lines (20, 40, 60, 80%)
                for pct in [20.0f32, 40.0, 60.0, 80.0] {
                    let y = py(pct);
                    let mut p = PathBuilder::stroke(px(1.0));
                    p.move_to(point(px(ox), px(y)));
                    p.line_to(point(px(ox + w), px(y)));
                    if let Ok(path) = p.build() {
                        window.paint_path(path, rgba(0x272e3d99));
                    }
                }

                // 3. Vertical grid lines (30, 40, 50, 60, 70, 80, 90°C)
                for tc in [30.0f32, 40.0, 50.0, 60.0, 70.0, 80.0, 90.0] {
                    let x = tx(tc);
                    let mut p = PathBuilder::stroke(px(1.0));
                    p.move_to(point(px(x), px(oy)));
                    p.line_to(point(px(x), px(oy + h)));
                    if let Ok(path) = p.build() {
                        window.paint_path(path, rgba(0x272e3d99));
                    }
                }

                // 4. Live GPU temperature vertical indicator
                let live_x = tx(cur_temp);
                let mut lp = PathBuilder::stroke(px(1.5));
                lp.move_to(point(px(live_x), px(oy)));
                lp.line_to(point(px(live_x), px(oy + h)));
                if let Ok(path) = lp.build() {
                    window.paint_path(path, rgba(0x38bdf8aa));
                }

                // 5. Fan curve polyline: left flat -> P0 -> P1 -> P2 -> right flat
                let p0 = point(px(tx(curve[0].temp_c as f32)), px(py(curve[0].speed_pct as f32)));
                let p1 = point(px(tx(curve[1].temp_c as f32)), px(py(curve[1].speed_pct as f32)));
                let p2 = point(px(tx(curve[2].temp_c as f32)), px(py(curve[2].speed_pct as f32)));
                let p_left = point(px(ox), p0.y);
                let p_right = point(px(ox + w), p2.y);

                let mut line = PathBuilder::stroke(px(2.5));
                line.move_to(p_left);
                line.line_to(p0);
                line.line_to(p1);
                line.line_to(p2);
                line.line_to(p_right);
                if let Ok(path) = line.build() {
                    window.paint_path(path, rgb(ACCENT));
                }
            },
        )
        .size_full();

        // Draggable point handles 1, 2, 3
        let measured_w: f32 = self.plot_bounds.get().size.width.into();
        let effective_w = if measured_w > 10.0 { measured_w } else { PLOT_W };
        let handle_ids = ["fan-pt-0", "fan-pt-1", "fan-pt-2"];
        let handles: Vec<_> = (0..3)
            .map(|i| {
                let pt = curve[i];
                let cx_pos = Self::temp_to_x(limits, pt.temp_c as f32, effective_w);
                let cy_pos = Self::pct_to_y(pt.speed_pct as f32);
                let is_dragging = self.dragging_point == Some(i);
                let bg = if is_dragging { 0xffffff } else { ACCENT };
                div()
                    .id(handle_ids[i])
                    .absolute()
                    .left(px(cx_pos - 11.0))
                    .top(px(cy_pos - 11.0))
                    .w(px(22.0))
                    .h(px(22.0))
                    .rounded_full()
                    .bg(rgb(bg))
                    .border_2()
                    .border_color(rgb(0x0f1117))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_xs()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(0x0b0e13))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            this.dragging_point = Some(i);
                            this.update_dragged_point(i, ev.position);
                            cx.notify();
                        }),
                    )
                    .child(format!("{}", i + 1))
            })
            .collect();

        // Y-axis labels
        let y_axis = div()
            .flex()
            .flex_col()
            .justify_between()
            .flex_shrink_0()
            .w(px(40.0))
            .h(px(PLOT_H))
            .pr(px(6.0))
            .items_end()
            .whitespace_nowrap()
            .text_xs()
            .text_color(rgb(TEXT_MUTED))
            .child("100%")
            .child("75%")
            .child("50%")
            .child("25%")
            .child("0%");

        // X-axis labels computed from hardware min..max temperature limits
        let min_t = limits.min_temp_c as f32;
        let max_t = limits.max_temp_c.max(limits.min_temp_c + 10) as f32;
        let x_ticks: Vec<String> = (0..6)
            .map(|i| {
                let t = (min_t + (max_t - min_t) * (i as f32 / 5.0)).round() as u32;
                format!("{t}°C")
            })
            .collect();
        let x_axis = div()
            .flex()
            .justify_between()
            .w_full()
            .pl(px(40.0))
            .text_xs()
            .text_color(rgb(TEXT_MUTED))
            .children(x_ticks);

        let plot_box = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h(px(PLOT_H))
            .rounded(px(6.0))
            .bg(rgb(BG_WINDOW))
            .border_1()
            .border_color(rgb(BORDER))
            .overflow_hidden()
            .child(graph_canvas)
            .child(
                div()
                    .absolute()
                    .left(px(6.0))
                    .bottom(px(4.0))
                    .text_xs()
                    .text_color(rgb(WARN))
                    .child(format!(
                        "FW floor: {}% ({} RPM min — GPU 0-RPM fan stop is VBIOS-controlled below P1)",
                        limits.min_pct, limits.min_rpm
                    )),
            )
            .children(handles);

        // Live point readout pills below the grid
        let readout = div()
            .flex()
            .items_center()
            .justify_between()
            .pt(px(4.0))
            .child(
                div()
                    .flex()
                    .gap(px(10.0))
                    .children((0..3).map(|i| {
                        let pt = curve[i];
                        let pct_span = limits.max_pct.saturating_sub(limits.min_pct).max(1) as f64;
                        let frac = ((pt.speed_pct.saturating_sub(limits.min_pct)) as f64 / pct_span)
                            .clamp(0.0, 1.0);
                        let est_rpm = (limits.min_rpm as f64
                            + frac * (limits.max_rpm.saturating_sub(limits.min_rpm) as f64))
                            .round() as u32;
                        div()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(5.0))
                            .bg(rgb(BG_ELEVATED))
                            .text_xs()
                            .text_color(rgb(TEXT_PRIMARY))
                            .child(format!(
                                "P{}: {}°C · {}% (~{} RPM)",
                                i + 1,
                                pt.temp_c,
                                pt.speed_pct,
                                est_rpm
                            ))
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(format!(
                        "HW Range: {}–{}% ({}–{} RPM)",
                        limits.min_pct, limits.max_pct, limits.min_rpm, limits.max_rpm
                    )),
            );

        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(div().flex().child(y_axis).child(plot_box))
            .child(x_axis)
            .child(readout)
    }

    fn render_vf_curve_grid(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let core_offset = self.core_offset as f32;
        let max_cap = self.max_core_clock_mhz as f32;
        let is_dragging_cap = matches!(self.vf_drag, Some(VfDragMode::Cap));
        let is_dragging_curve = matches!(self.vf_drag, Some(VfDragMode::Curve { .. }));
        let show_trail = self.show_vf_trail;
        let vf_bounds_cell = self.vf_plot_bounds.clone();
        let voltage_boost_pct = if self.max_core_clock_mhz > 0 {
            0.0
        } else {
            self.voltage_boost_pct as f32
        };
        let live_clk = self.snap.telemetry.core_clock_mhz as f32;
        let live_mv = self.snap.core_voltage_mv as f32;
        let history_pts: Vec<(f32, f32)> = self
            .vf_history
            .iter()
            .map(|&(c, v)| (c as f32, v as f32))
            .collect();
        let autotune_pts: Vec<(f32, f32, bool)> = self
            .autotune_log
            .iter()
            .filter(|s| s.peak_clock_mhz >= VF_MIN_CLK as u32 && s.peak_voltage_mv >= 650)
            .map(|s| (s.peak_clock_mhz as f32, s.peak_voltage_mv as f32, s.passed))
            .collect();
        let def_w = self.snap.telemetry.power_limit.default_w;
        let cur_pl_w = self.power_limit_w;

        // Model axis ranges: X = Core Clock (MHz), Y = Voltage (mV)
        const MIN_CLK: f32 = VF_MIN_CLK;
        const MAX_CLK: f32 = VF_MAX_CLK;
        const MIN_MV: f32 = 650.0;
        const MAX_MV: f32 = 1150.0;
        const STOCK_MIN_MV: f32 = 700.0;
        const STOCK_MAX_MV: f32 = 1075.0;
        const STOCK_BASE_CLK: f32 = 1200.0;
        const STOCK_SPAN_CLK: f32 = 1650.0; // 1200 -> 2850 MHz stock range
        const CURVE_EXP: f32 = 0.68;

        let stock_clk_for_mv = |mv: f32| -> f32 {
            let t = ((mv - STOCK_MIN_MV) / (STOCK_MAX_MV - STOCK_MIN_MV)).max(0.0);
            STOCK_BASE_CLK + STOCK_SPAN_CLK * t.powf(CURVE_EXP)
        };
        let mv_for_tuned_clk = |clk: f32, offset: f32| -> f32 {
            let stock_f = (clk - offset - STOCK_BASE_CLK).max(0.0);
            let u = (stock_f / STOCK_SPAN_CLK).clamp(0.0, 1.35);
            STOCK_MIN_MV + (STOCK_MAX_MV - STOCK_MIN_MV) * u.powf(1.0 / CURVE_EXP)
        };

        let peak_mv_unlocked = STOCK_MAX_MV + (voltage_boost_pct / 100.0) * 50.0;
        let cap_active = max_cap > 0.0;
        let active_curve_color = if cap_active && self.core_offset > 0 {
            0x38bdf8u32
        } else if cap_active {
            WARN
        } else {
            ACCENT
        };

        let est_cap_mv = if cap_active {
            Some(mv_for_tuned_clk(max_cap, core_offset).clamp(STOCK_MIN_MV, peak_mv_unlocked))
        } else {
            None
        };
        let stock_at_cap_mv = if cap_active {
            Some(mv_for_tuned_clk(max_cap, 0.0).clamp(STOCK_MIN_MV, STOCK_MAX_MV))
        } else {
            None
        };

        let vf_canvas = canvas(
            move |bounds, _, _| {
                vf_bounds_cell.set(bounds);
                bounds
            },
            move |bounds, _, window, _| {
                let ox: f32 = bounds.origin.x.into();
                let oy: f32 = bounds.origin.y.into();
                let w: f32 = bounds.size.width.into();
                let h: f32 = bounds.size.height.into();
                if w <= 1.0 || h <= 1.0 {
                    return;
                }

                let cx_fn = |clk: f32| {
                    ox + ((clk - MIN_CLK) / (MAX_CLK - MIN_CLK)).clamp(0.0, 1.0) * w
                };
                let vy_fn = |mv: f32| {
                    oy + (1.0 - ((mv - MIN_MV) / (MAX_MV - MIN_MV)).clamp(0.0, 1.0)) * h
                };

                // 1. Horizontal grid lines (750, 850, 950, 1050 mV)
                for mv in [750.0f32, 850.0, 950.0, 1050.0] {
                    let y = vy_fn(mv);
                    let mut p = PathBuilder::stroke(px(1.0));
                    p.move_to(point(px(ox), px(y)));
                    p.line_to(point(px(ox + w), px(y)));
                    if let Ok(path) = p.build() {
                        window.paint_path(path, rgba(0x272e3d99));
                    }
                }

                // 2. Vertical grid lines (1000, 1500, 2000, 2500, 3000 MHz)
                for clk in [1000.0f32, 1500.0, 2000.0, 2500.0, 3000.0] {
                    let x = cx_fn(clk);
                    let mut p = PathBuilder::stroke(px(1.0));
                    p.move_to(point(px(x), px(oy)));
                    p.line_to(point(px(x), px(oy + h)));
                    if let Ok(path) = p.build() {
                        window.paint_path(path, rgba(0x272e3d99));
                    }
                }

                // 3. Blocked-out right zone when Max Clock Cap is set
                if cap_active {
                    let cap_x = cx_fn(max_cap);
                    let blocked_w = (ox + w - cap_x).max(0.0);
                    if blocked_w > 0.5 {
                        window.paint_quad(fill(
                            Bounds::new(point(px(cap_x), px(oy)), size(px(blocked_w), px(h))),
                            rgba(0xef444424),
                        ));
                    }
                    let mut cap_line = PathBuilder::stroke(px(if is_dragging_cap { 2.5 } else { 1.5 }));
                    cap_line.move_to(point(px(cap_x), px(oy)));
                    cap_line.line_to(point(px(cap_x), px(oy + h)));
                    if let Ok(path) = cap_line.build() {
                        window.paint_path(
                            path,
                            if is_dragging_cap {
                                rgb(0xffffff)
                            } else {
                                rgba(0xf87171cc)
                            },
                        );
                    }
                    // Slim draggable grip on the cap line
                    let handle_w = 4.0f32;
                    let handle_h = 16.0f32;
                    let hx = (cap_x - handle_w * 0.5).clamp(ox, ox + w - handle_w);
                    let hy = oy + h - handle_h - 6.0;
                    window.paint_quad(fill(
                        Bounds::new(point(px(hx), px(hy)), size(px(handle_w), px(handle_h))),
                        if is_dragging_cap {
                            rgb(0xffffff)
                        } else {
                            rgba(0xf87171dd)
                        },
                    ));
                } else {
                    // Subtle right-edge grip indicating the cap curtain can be pulled in
                    let handle_w = 4.0f32;
                    let handle_h = 16.0f32;
                    let hx = ox + w - handle_w - 2.0;
                    let hy = oy + h - handle_h - 6.0;
                    window.paint_quad(fill(
                        Bounds::new(point(px(hx), px(hy)), size(px(handle_w), px(handle_h))),
                        rgba(0xf8717166),
                    ));
                }

                // 4. Stock reference V/F curve (muted)
                let steps = 40usize;
                let mut stock_path = PathBuilder::stroke(px(1.5));
                for i in 0..=steps {
                    let frac = i as f32 / steps as f32;
                    let mv = STOCK_MIN_MV + frac * (STOCK_MAX_MV - STOCK_MIN_MV);
                    let clk = stock_clk_for_mv(mv).clamp(MIN_CLK, MAX_CLK);
                    let pt = point(px(cx_fn(clk)), px(vy_fn(mv)));
                    if i == 0 {
                        stock_path.move_to(pt);
                    } else {
                        stock_path.line_to(pt);
                    }
                }
                if let Ok(path) = stock_path.build() {
                    window.paint_path(path, rgba(0x8b95a788));
                }

                // 5. Tuned V/F curve (active region up to cap, plus dimmed tail past cap)
                let mut active_pts: Vec<(f32, f32)> = Vec::with_capacity(steps + 2);
                let mut clipped_pts: Vec<(f32, f32)> = Vec::new();
                for i in 0..=steps {
                    let frac = i as f32 / steps as f32;
                    let mv = STOCK_MIN_MV + frac * (peak_mv_unlocked - STOCK_MIN_MV);
                    let clk = (stock_clk_for_mv(mv) + core_offset).clamp(MIN_CLK, MAX_CLK);
                    if cap_active && clk > max_cap {
                        clipped_pts.push((clk, mv));
                    } else {
                        active_pts.push((clk, mv));
                    }
                }
                if cap_active {
                    let cap_mv = mv_for_tuned_clk(max_cap, core_offset)
                        .clamp(STOCK_MIN_MV, peak_mv_unlocked);
                    if max_cap >= (STOCK_BASE_CLK + core_offset).clamp(MIN_CLK, MAX_CLK) {
                        active_pts.push((max_cap.clamp(MIN_CLK, MAX_CLK), cap_mv));
                        if !clipped_pts.is_empty() {
                            clipped_pts.insert(0, (max_cap.clamp(MIN_CLK, MAX_CLK), cap_mv));
                        }
                    }
                }

                if clipped_pts.len() >= 2 {
                    let mut tail = PathBuilder::stroke(px(1.5));
                    for (idx, &(clk, mv)) in clipped_pts.iter().enumerate() {
                        let pt = point(px(cx_fn(clk)), px(vy_fn(mv)));
                        if idx == 0 {
                            tail.move_to(pt);
                        } else {
                            tail.line_to(pt);
                        }
                    }
                    if let Ok(path) = tail.build() {
                        window.paint_path(path, rgba(0xf8717155));
                    }
                }

                if active_pts.len() >= 2 {
                    let mut tuned = PathBuilder::stroke(px(if is_dragging_curve { 3.2 } else { 2.5 }));
                    for (idx, &(clk, mv)) in active_pts.iter().enumerate() {
                        let pt = point(px(cx_fn(clk)), px(vy_fn(mv)));
                        if idx == 0 {
                            tuned.move_to(pt);
                        } else {
                            tuned.line_to(pt);
                        }
                    }
                    if let Ok(path) = tuned.build() {
                        window.paint_path(
                            path,
                            if is_dragging_curve {
                                rgb(0xffffff)
                            } else {
                                rgb(active_curve_color)
                            },
                        );
                    }
                }

                // 6. Highlighted peak point at cap (or unlocked peak)
                if let Some(&(end_clk, end_mv)) = active_pts.last() {
                    let ex = cx_fn(end_clk);
                    let ey = vy_fn(end_mv);
                    // Horizontal voltage guide line from Y-axis to peak point
                    let mut hline = PathBuilder::stroke(px(1.0));
                    hline.move_to(point(px(ox), px(ey)));
                    hline.line_to(point(px(ex), px(ey)));
                    if let Ok(path) = hline.build() {
                        window.paint_path(path, rgba(0x38bdf866));
                    }
                    window.paint_quad(fill(
                        Bounds::new(point(px(ex - 4.0), px(ey - 4.0)), size(px(8.0), px(8.0))),
                        rgb(active_curve_color),
                    ));
                }

                // 6b. Observed live (MHz, mV) trail & Auto-Tune points (opt-in via checkbox)
                if show_trail {
                    let hist_len = history_pts.len();
                    for (i, &(hc, hv)) in history_pts.iter().enumerate() {
                        if hc < MIN_CLK || hv < MIN_MV {
                            continue;
                        }
                        let age_frac = if hist_len <= 1 {
                            1.0
                        } else {
                            (i + 1) as f32 / hist_len as f32
                        };
                        let alpha = (0x24 as f32 + age_frac * (0x99 - 0x24) as f32).round() as u32;
                        let hx = cx_fn(hc);
                        let hy = vy_fn(hv);
                        window.paint_quad(fill(
                            Bounds::new(point(px(hx - 2.0), px(hy - 2.0)), size(px(4.0), px(4.0))),
                            rgba(0x38bdf800 | (alpha & 0xff)),
                        ));
                    }

                    for &(ac, av, passed) in &autotune_pts {
                        if ac < MIN_CLK || av < MIN_MV {
                            continue;
                        }
                        let ax = cx_fn(ac);
                        let ay = vy_fn(av);
                        let col = if passed { 0x4ade80bb } else { 0xf87171bb };
                        window.paint_quad(fill(
                            Bounds::new(point(px(ax - 2.5), px(ay - 2.5)), size(px(5.0), px(5.0))),
                            rgba(col),
                        ));
                    }
                }

                // 7. Live GPU operating point dot (Core Clock, Core Voltage)
                if live_clk >= MIN_CLK && live_mv >= MIN_MV {
                    let lx = cx_fn(live_clk);
                    let ly = vy_fn(live_mv);
                    window.paint_quad(fill(
                        Bounds::new(point(px(lx - 5.0), px(ly - 5.0)), size(px(10.0), px(10.0))),
                        rgba(0xffffff55),
                    ));
                    window.paint_quad(fill(
                        Bounds::new(point(px(lx - 3.0), px(ly - 3.0)), size(px(6.0), px(6.0))),
                        rgb(0xffffff),
                    ));
                }
            },
        )
        .size_full();

        let y_axis = div()
            .flex()
            .flex_col()
            .justify_between()
            .flex_shrink_0()
            .h(px(VF_PLOT_H))
            .w(px(54.0))
            .pr(px(6.0))
            .items_end()
            .whitespace_nowrap()
            .text_xs()
            .text_color(rgb(TEXT_MUTED))
            .child("1150mV")
            .child("950mV")
            .child("750mV")
            .child("650mV");

        let x_axis = div()
            .flex()
            .justify_between()
            .w_full()
            .pl(px(54.0))
            .text_xs()
            .text_color(rgb(TEXT_MUTED))
            .child("500")
            .child("1000")
            .child("1500")
            .child("2000")
            .child("2500")
            .child("3000")
            .child("3500 MHz");

        let cap_overlay_label = if let (Some(est_mv), Some(stock_mv)) = (est_cap_mv, stock_at_cap_mv) {
            let saved_mv = (stock_mv - est_mv).round() as i32;
            if saved_mv > 0 {
                format!(
                    "Cap: {} MHz · est. ~{:.0} mV (-{} mV vs stock @ cap)",
                    self.max_core_clock_mhz, est_mv, saved_mv
                )
            } else {
                format!(
                    "Cap: {} MHz · est. ~{:.0} mV (blocked > {} MHz)",
                    self.max_core_clock_mhz, est_mv, self.max_core_clock_mhz
                )
            }
        } else if self.voltage_boost_pct > 0 {
            format!(
                "Unlocked · Voltage Boost +{}% (est. peak ~{:.0} mV)",
                self.voltage_boost_pct, peak_mv_unlocked
            )
        } else {
            format!("Unlocked · Core {:+} MHz (schematic V/F curve)", self.core_offset)
        };

        let plot_border = if is_dragging_cap {
            0xf87171
        } else if is_dragging_curve {
            active_curve_color
        } else {
            BORDER
        };

        let plot_box = div()
            .id("vf-plot")
            .relative()
            .flex_1()
            .min_w_0()
            .h(px(VF_PLOT_H))
            .rounded(px(6.0))
            .bg(rgb(BG_WINDOW))
            .border_1()
            .border_color(rgb(plot_border))
            .overflow_hidden()
            .cursor_ew_resize()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    this.commit_focused_input();
                    this.start_vf_drag(ev.position);
                    cx.notify();
                }),
            )
            .child(vf_canvas)
            .child(
                div()
                    .absolute()
                    .left(px(6.0))
                    .top(px(4.0))
                    .text_xs()
                    .text_color(rgb(active_curve_color))
                    .child(cap_overlay_label),
            );

        let pl_tag = if def_w > 0 {
            format!("PL: {cur_pl_w}/{def_w} W")
        } else {
            format!("PL: {cur_pl_w} W")
        };

        let trail_checkbox = div()
            .id("vf-trail-toggle")
            .flex()
            .items_center()
            .gap(px(5.0))
            .cursor_pointer()
            .on_click(cx.listener(|this, _, _, cx| {
                this.show_vf_trail = !this.show_vf_trail;
                cx.notify();
            }))
            .child(
                div()
                    .w(px(12.0))
                    .h(px(12.0))
                    .rounded(px(3.0))
                    .bg(rgb(if show_trail { ACCENT } else { BG_WINDOW }))
                    .border_1()
                    .border_color(rgb(if show_trail { ACCENT } else { BORDER }))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(0x0b0e13))
                    .child(if show_trail { "✓" } else { "" }),
            )
            .child(
                div()
                    .text_color(rgb(if show_trail { TEXT_PRIMARY } else { TEXT_MUTED }))
                    .child("Show trail"),
            );

        let legend = div()
            .flex()
            .items_center()
            .justify_between()
            .w_full()
            .pl(px(54.0))
            .text_xs()
            .text_color(rgb(TEXT_MUTED))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child("— Stock V/F")
                    .child(
                        div()
                            .text_color(rgb(active_curve_color))
                            .child("━ Tuned V/F"),
                    )
                    .child(div().text_color(rgb(0xf87171)).child("▓ Blocked > Cap"))
                    .child(trail_checkbox),
            )
            .child(format!(
                "● Live: {} MHz / {} mV · {pl_tag}",
                self.snap.telemetry.core_clock_mhz, self.snap.core_voltage_mv
            ));

        div()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .child(div().flex().child(y_axis).child(plot_box))
            .child(x_axis)
            .child(legend)
    }
}

impl Render for NvCtlView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = &self.snap.telemetry;
        let limits = self.snap.fan_limits;
        let fan_summary = if self.snap.fans.is_empty() {
            "N/A".to_string()
        } else if self.snap.fans.len() == 1 {
            let f = &self.snap.fans[0];
            format!("{}% · {} RPM", f.speed_pct, f.rpm)
        } else {
            let avg_pct = (self.snap.fans.iter().map(|f| f.speed_pct).sum::<u32>()
                + self.snap.fans.len() as u32 / 2)
                / self.snap.fans.len() as u32;
            let avg_rpm = (self.snap.fans.iter().map(|f| f.rpm).sum::<u32>()
                + self.snap.fans.len() as u32 / 2)
                / self.snap.fans.len() as u32;
            format!("{avg_pct}% · {avg_rpm} RPM")
        };

        let admin_el = if self.snap.is_admin {
            div()
                .px(px(8.0))
                .py(px(2.0))
                .rounded(px(5.0))
                .bg(rgb(0x16331b))
                .text_xs()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(rgb(ACCENT))
                .child("Admin")
        } else {
            div()
                .px(px(8.0))
                .py(px(2.0))
                .rounded(px(5.0))
                .bg(rgb(0x3a2a12))
                .text_xs()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(rgb(WARN))
                .child("Non-Admin")
        };

        // --- Header ---
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .gap(px(8.0))
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_base()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child(t.name.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .bg(rgb(BG_ELEVATED))
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!("Driver {}", t.driver_version)),
                    )
                    .child(admin_el),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .gap(px(6.0))
                    .child(self.small_btn(
                        "prof-save",
                        "Save",
                        self.preset_panel == Some(PresetPanel::Save),
                        |this, _, window, cx| this.open_save_preset_panel(window, cx),
                        cx,
                    ))
                    .child(self.small_btn(
                        "prof-load",
                        "Load",
                        self.preset_panel == Some(PresetPanel::Load),
                        |this, _, _, cx| this.open_load_preset_panel(cx),
                        cx,
                    ))
                    .child(div().w(px(1.0)).h(px(16.0)).mx(px(2.0)).bg(rgb(BORDER)))
                    .child(self.toggle_switch(
                        "overlay-toggle",
                        "Overlay",
                        self.overlay_running,
                        |this, _, _, cx| this.toggle_overlay(cx),
                        cx,
                    ))
                    .child(self.toggle_switch(
                        "startup-toggle",
                        "Startup",
                        self.startup_enabled,
                        |this, _, _, cx| this.toggle_startup(cx),
                        cx,
                    )),
            );

        // --- Floating Named Preset Save/Load Popover (anchored under Save/Load, zero layout shift) ---
        let preset_popover = self.preset_panel.map(|panel| {
            let body = match panel {
                PresetPanel::Save => {
                    let typed_sanitized = profile::sanitize_preset_name(&self.preset_name_input);
                    let will_overwrite = !typed_sanitized.is_empty()
                        && self
                            .saved_presets
                            .iter()
                            .any(|p| p.eq_ignore_ascii_case(&typed_sanitized));
                    let save_label = if will_overwrite {
                        "Overwrite"
                    } else {
                        "Save Preset"
                    };
                    let input_display = if self.preset_name_input.is_empty() {
                        "|".to_string()
                    } else {
                        format!("{}|", self.preset_name_input)
                    };
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(rgb(TEXT_PRIMARY))
                                        .child("Save Named Preset"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(TEXT_MUTED))
                                        .child("Enter to save · Esc to close"),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id("preset-name-input")
                                        .flex_1()
                                        .h(px(28.0))
                                        .px(px(8.0))
                                        .rounded(px(6.0))
                                        .bg(rgb(BG_WINDOW))
                                        .border_1()
                                        .border_color(rgb(ACCENT))
                                        .flex()
                                        .items_center()
                                        .text_xs()
                                        .text_color(rgb(TEXT_PRIMARY))
                                        .cursor_text()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                this.commit_focused_input();
                                                window.focus(&this.focus_handle, cx);
                                                cx.notify();
                                            }),
                                        )
                                        .child(input_display),
                                )
                                .child(self.primary_btn(
                                    "preset-save-confirm",
                                    save_label,
                                    "✓ Saved",
                                    |this, _, _, cx| this.confirm_save_named_preset(cx),
                                    cx,
                                ))
                                .child(self.small_btn(
                                    "preset-save-cancel",
                                    "Cancel",
                                    false,
                                    |this, _, _, cx| {
                                        this.preset_panel = None;
                                        cx.notify();
                                    },
                                    cx,
                                )),
                        )
                        .when(!self.saved_presets.is_empty(), |el| {
                            el.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(TEXT_MUTED))
                                            .child("Existing:"),
                                    )
                                    .children(self.saved_presets.iter().enumerate().map(|(i, name)| {
                                        let n = name.clone();
                                        div()
                                            .id(("preset-pick-save", i))
                                            .px(px(8.0))
                                            .py(px(2.0))
                                            .rounded(px(5.0))
                                            .bg(rgb(BG_CARD))
                                            .border_1()
                                            .border_color(rgb(BORDER))
                                            .hover(|s| s.bg(rgb(BG_ELEVATED_HOVER)))
                                            .cursor_pointer()
                                            .text_xs()
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.preset_name_input = n.clone();
                                                window.focus(&this.focus_handle, cx);
                                                cx.notify();
                                            }))
                                            .child(name.clone())
                                    })),
                            )
                        })
                }
                PresetPanel::Load => div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("Load Preset"),
                            )
                            .child(self.small_btn(
                                "preset-load-close",
                                "Close",
                                false,
                                |this, _, _, cx| {
                                    this.preset_panel = None;
                                    cx.notify();
                                },
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap(px(6.0))
                            .when(self.saved_presets.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(TEXT_MUTED))
                                        .child("No named presets saved yet — click Save to create one."),
                                )
                            })
                            .children(self.saved_presets.iter().enumerate().map(|(i, name)| {
                                let load_name = name.clone();
                                let del_name = name.clone();
                                let is_active =
                                    self.active_preset_name.as_deref() == Some(name.as_str());
                                div()
                                    .flex()
                                    .items_center()
                                    .rounded(px(6.0))
                                    .bg(rgb(if is_active {
                                        ACCENT_SUBTLE_BG
                                    } else {
                                        BG_CARD
                                    }))
                                    .border_1()
                                    .border_color(rgb(if is_active { ACCENT } else { BORDER }))
                                    .child(
                                        div()
                                            .id(("preset-load-item", i))
                                            .px(px(8.0))
                                            .py(px(4.0))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(rgb(BG_ELEVATED_HOVER)))
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(rgb(if is_active {
                                                ACCENT_TEXT
                                            } else {
                                                TEXT_PRIMARY
                                            }))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.load_named_preset(&load_name, cx);
                                            }))
                                            .child(name.clone()),
                                    )
                                    .child(
                                        div()
                                            .id(("preset-del-item", i))
                                            .px(px(6.0))
                                            .py(px(4.0))
                                            .cursor_pointer()
                                            .hover(|s| s.text_color(rgb(DANGER)))
                                            .text_xs()
                                            .text_color(rgb(TEXT_MUTED))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.delete_named_preset(&del_name, cx);
                                            }))
                                            .child("×"),
                                    )
                            })),
                    ),
            };

            div()
                .id("preset-popover-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x00000044))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.preset_panel = None;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .id("preset-popover-card")
                        .absolute()
                        .top(px(46.0))
                        .right(px(12.0))
                        .w(px(440.0))
                        .p(px(12.0))
                        .rounded(px(10.0))
                        .bg(rgb(BG_ELEVATED))
                        .border_1()
                        .border_color(rgb(BORDER))
                        .shadow_lg()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(body),
                )
        });

        // --- Live Telemetry Row ---
        let live_eff = if self.overlay_fps >= 1.0 && t.power_draw_w >= 1.0 {
            Some(self.overlay_fps / t.power_draw_w)
        } else {
            None
        };
        let eff_val = if let Some(eff) = live_eff {
            format!(
                "{:.2} ({:.0} FPS / {:.0} W)",
                eff, self.overlay_fps, t.power_draw_w
            )
        } else if !self.overlay_running {
            "Overlay Off".to_string()
        } else {
            "--".to_string()
        };
        let (eff_badge_txt, eff_badge_col) = if self.stock_capture_settle_ticks.is_some() {
            (Some("sampling stock…".to_string()), WARN)
        } else if let (Some(cur), Some((base, _))) = (live_eff, self.stock_efficiency.as_ref()) {
            if *base > 0.001 {
                let pct = ((cur - *base) / *base) * 100.0;
                let col = if pct >= 0.5 {
                    ACCENT
                } else if pct <= -0.5 {
                    WARN
                } else {
                    TEXT_MUTED
                };
                (Some(format!("{:+.1}% vs stock", pct)), col)
            } else {
                (None, TEXT_MUTED)
            }
        } else {
            (None, TEXT_MUTED)
        };

        let efficiency_pill = div()
            .flex()
            .flex_col()
            .min_w(px(195.0))
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(8.0))
            .bg(rgb(BG_CARD))
            .border_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .child("Efficiency"),
                    )
                    .when_some(eff_badge_txt, |el, badge| {
                        el.child(
                            div()
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(rgb(eff_badge_col))
                                .child(badge),
                        )
                    }),
            )
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(rgb(TEXT_PRIMARY))
                    .child(eff_val),
            );

        let perf_cap = interpret_perf_cap(
            t.perf_cap_reasons,
            t.gpu_util_pct,
            t.core_clock_mhz,
            self.active_max_core_clock_mhz,
            t.power_draw_w,
            t.power_limit.current_w,
            t.power_limit.max_w,
        );
        let (pc_fg, pc_bg, pc_border) = match perf_cap.severity {
            PerfCapSeverity::Danger => (DANGER_TEXT, DANGER_BG, DANGER),
            PerfCapSeverity::Warn => (WARN, 0x33240d, WARN),
            PerfCapSeverity::Info => (0x38bdf8, 0x102a3a, 0x38bdf8),
            PerfCapSeverity::Good => (ACCENT_TEXT, ACCENT_SUBTLE_BG, ACCENT),
            PerfCapSeverity::Neutral => (TEXT_MUTED, BG_ELEVATED, BORDER),
        };

        let perfcap_hint_row = div()
            .flex()
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(rgb(pc_bg))
                    .border_1()
                    .border_color(rgb(pc_border))
                    .text_xs()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(pc_fg))
                    .child(perf_cap.short_label),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .line_height(px(16.0))
                    .text_color(rgb(TEXT_PRIMARY))
                    .child(format!("{} — {}", perf_cap.title, perf_cap.explanation)),
            );

        let telemetry_row = div()
            .flex()
            .gap(px(8.0))
            .child(self.render_telemetry_pill("GPU Temp", format!("{} °C", t.temp_c)))
            .child(self.render_telemetry_pill(
                &format!("Core · {}%", t.gpu_util_pct),
                format!("{} MHz", t.core_clock_mhz),
            ))
            .child(self.render_telemetry_pill(
                "Voltage",
                format!("{} mV", self.snap.core_voltage_mv),
            ))
            .child(self.render_telemetry_pill("Memory", format!("{} MHz", t.mem_clock_mhz)))
            .child(self.render_telemetry_pill(
                "Power",
                format!("{:.0} / {} W", t.power_draw_w, t.power_limit.current_w),
            ))
            .child(efficiency_pill)
            .child(self.render_telemetry_pill("Fans", fan_summary));

        // Recent FurMark Auto-Tune step log (last 4 entries)
        let recent_steps: Vec<StepResult> = self
            .autotune_log
            .iter()
            .rev()
            .take(4)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();

        // Live tuning-mode summary explaining how Core Offset + Max Clock Cap + Power Limit interact
        let def_w = t.power_limit.default_w;
        let (mode_badge, mode_color, mode_bg, mode_explain) =
            if self.core_offset > 0 && self.max_core_clock_mhz > 0 {
                (
                    "UNDERVOLT",
                    0x38bdf8u32,
                    0x102a3au32,
                    format!(
                        "Core {:+} MHz shifts the V/F curve up while the {} MHz cap cuts off high-voltage bins → hits ~{} MHz at lower mV & W. Push Core Offset higher to undervolt deeper.",
                        self.core_offset, self.max_core_clock_mhz, self.max_core_clock_mhz
                    ),
                )
            } else if self.core_offset <= 0 && self.max_core_clock_mhz > 0 {
                (
                    "DOWNCLOCK",
                    WARN,
                    0x33260eu32,
                    format!(
                        "Capped at {} MHz without a positive Core Offset → lowers watts by running slower. Add +Core Offset to undervolt and keep higher speed per mV.",
                        self.max_core_clock_mhz
                    ),
                )
            } else if self.core_offset > 0 && self.max_core_clock_mhz == 0 {
                let pl_note = if def_w > 0 && self.power_limit_w < def_w {
                    format!(" (power capped at {} W)", self.power_limit_w)
                } else if self.voltage_boost_pct > 0 {
                    format!(" (+{}% peak voltage headroom)", self.voltage_boost_pct)
                } else {
                    String::new()
                };
                (
                    "OVERCLOCK",
                    ACCENT,
                    0x16331bu32,
                    format!(
                        "Core {:+} MHz with unlocked cap → boosts higher across stock voltage{pl_note}. Set Max Clock Cap (e.g. 2700 MHz) to turn this into an undervolt.",
                        self.core_offset
                    ),
                )
            } else if def_w > 0 && self.power_limit_w < def_w {
                (
                    "POWER CAP",
                    0x38bdf8u32,
                    0x102a3au32,
                    format!(
                        "Limited to {} W (stock {} W) on stock V/F curve. Add +Core Offset to recover FPS at this same wattage.",
                        self.power_limit_w, def_w
                    ),
                )
            } else {
                (
                    "STOCK",
                    TEXT_MUTED,
                    BG_ELEVATED,
                    "Factory V/F curve. +Core Offset alone = Overclock · +Core Offset + Max Clock Cap = Undervolt (same clock at lower mV & W)."
                        .to_string(),
                )
            };

        let tuning_hint_row = div()
            .flex()
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(rgb(mode_bg))
                    .text_xs()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(mode_color))
                    .child(mode_badge),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .line_height(px(16.0))
                    .text_color(rgb(TEXT_PRIMARY))
                    .child(mode_explain),
            );

        let tuning_guide_box = div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(6.0))
            .bg(rgb(BG_WINDOW))
            .border_1()
            .border_color(rgb(BORDER))
            .child(tuning_hint_row)
            .child(div().w_full().h(px(1.0)).bg(rgb(BORDER)))
            .child(perfcap_hint_row);

        let show_tuning_guide = self.show_tuning_guide;
        let tuning_guide_link = div()
            .id("tuning-guide-toggle")
            .text_xs()
            .text_color(rgb(if show_tuning_guide {
                ACCENT_TEXT
            } else {
                TEXT_MUTED
            }))
            .underline()
            .cursor_pointer()
            .hover(|s| s.text_color(rgb(ACCENT_TEXT)))
            .on_click(cx.listener(|this, _, _, cx| {
                this.show_tuning_guide = !this.show_tuning_guide;
                cx.notify();
            }))
            .child(if show_tuning_guide {
                "Tuning guide ▾"
            } else {
                "Tuning guide ▸"
            });

        // --- Card 1: Overclocking, Voltage & Auto-Tune ---
        let oc_card = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(10.0))
            .rounded(px(10.0))
            .bg(rgb(BG_CARD))
            .border_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("Overclocking, Voltage & Power Limit"),
                            )
                            .child(tuning_guide_link),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(self.action_btn(
                                "oc-reset",
                                "Reset",
                                "✓ Reset",
                                |this, _, _, cx| this.reset_oc(cx),
                                cx,
                            ))
                            .child(self.primary_btn(
                                "oc-apply",
                                "Apply OC",
                                "✓ Applied",
                                |this, _, _, cx| this.apply_oc(cx),
                                cx,
                            )),
                    ),
            )
            .when(show_tuning_guide, |el| el.child(tuning_guide_box))
            .child(self.render_oc_slider_row(
                OcField::Core,
                "Core Offset",
                "MHz",
                t.core_offset.current_mhz,
                cx,
            ))
            .child(self.render_oc_slider_row(
                OcField::Mem,
                "Memory Offset (1:1)",
                "MHz",
                t.mem_offset.current_mhz,
                cx,
            ))
            .child(self.render_oc_slider_row(
                OcField::Power,
                "Power Limit",
                "W",
                t.power_limit.current_w as i32,
                cx,
            ))
            .child(self.render_oc_slider_row(
                OcField::Voltage,
                "Core Voltage Boost",
                "%",
                self.snap.voltage_boost_pct as i32,
                cx,
            ))
            .child(self.render_oc_slider_row(
                OcField::MaxClock,
                "Max Clock Cap",
                "MHz",
                self.active_max_core_clock_mhz as i32,
                cx,
            ))
            .child(self.render_vf_curve_grid(cx))
            // FurMark Auto-Tune strip
            .child(div().w_full().h(px(1.0)).my(px(2.0)).bg(rgb(BORDER)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("Auto-Tune (10s FurMark)"),
                            )
                            .child(self.small_btn(
                                "at-core",
                                "Core",
                                self.autotune_target == AutoTuneTarget::Core,
                                |this, _, _, cx| {
                                    if !this.autotune_running {
                                        this.autotune_target = AutoTuneTarget::Core;
                                        cx.notify();
                                    }
                                },
                                cx,
                            ))
                            .child(self.small_btn(
                                "at-mem",
                                "Mem",
                                self.autotune_target == AutoTuneTarget::Memory,
                                |this, _, _, cx| {
                                    if !this.autotune_running {
                                        this.autotune_target = AutoTuneTarget::Memory;
                                        cx.notify();
                                    }
                                },
                                cx,
                            ))
                            .child(self.small_btn(
                                "at-both",
                                "Core + Mem",
                                self.autotune_target == AutoTuneTarget::CoreAndMem,
                                |this, _, _, cx| {
                                    if !this.autotune_running {
                                        this.autotune_target = AutoTuneTarget::CoreAndMem;
                                        cx.notify();
                                    }
                                },
                                cx,
                            ))
                            .child(self.small_btn(
                                "at-eff",
                                "V/F Undervolt",
                                self.autotune_target == AutoTuneTarget::Efficiency,
                                |this, _, _, cx| {
                                    if !this.autotune_running {
                                        this.autotune_target = AutoTuneTarget::Efficiency;
                                        cx.notify();
                                    }
                                },
                                cx,
                            )),
                    )
                    .child(self.small_btn(
                        "at-run",
                        if self.autotune_running {
                            "Stop Auto-Tune"
                        } else {
                            "Start Auto-Tune"
                        },
                        self.autotune_running,
                        |this, _, _, cx| this.toggle_autotune(cx),
                        cx,
                    )),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(if self.autotune_running { ACCENT } else { TEXT_MUTED }))
                    .child(self.autotune_status.clone()),
            )
            .when(!recent_steps.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .p(px(6.0))
                        .rounded(px(6.0))
                        .bg(rgb(BG_WINDOW))
                        .border_1()
                        .border_color(rgb(BORDER))
                        .children(recent_steps.into_iter().map(|s| {
                            let col = if s.passed { ACCENT } else { DANGER };
                            let fps_txt = s
                                .avg_fps
                                .map(|f| format!("{f} FPS"))
                                .unwrap_or_else(|| "-- FPS".to_string());
                            div()
                                .flex()
                                .justify_between()
                                .text_xs()
                                .child(
                                    div()
                                        .text_color(rgb(TEXT_PRIMARY))
                                        .child(format!(
                                            "[{}] Core {:+} · Mem {:+} MHz · {fps_txt} · {} MHz / {} mV / {:.0}W / {}°C",
                                            s.phase,
                                            s.core_offset_mhz,
                                            s.mem_offset_mhz,
                                            s.peak_clock_mhz,
                                            s.peak_voltage_mv,
                                            s.peak_power_w,
                                            s.peak_temp_c
                                        )),
                                )
                                .child(div().text_color(rgb(col)).child(s.note))
                        })),
                )
            });

        // --- Card 2: Fan Control ---
        let mut fan_body = div().flex().flex_col().gap(px(8.0));
        match self.fan_tab {
            FanTab::Firmware => {
                fan_body = fan_body.child(self.render_fan_curve_grid(cx));
            }
            FanTab::Manual => {
                let min_p = limits.min_pct;
                let max_p = limits.max_pct;
                fan_body = fan_body.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(rgb(TEXT_PRIMARY))
                                .child(format!(
                                    "Manual Speed: {}% (HW range {}..{}%)",
                                    self.manual_fan_pct, min_p, max_p
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(4.0))
                                .child(self.small_btn(
                                    "man-30",
                                    "30%",
                                    self.manual_fan_pct == 30,
                                    move |this, _, _, cx| {
                                        this.manual_fan_pct = 30u32.clamp(min_p, max_p);
                                        cx.notify();
                                    },
                                    cx,
                                ))
                                .child(self.small_btn(
                                    "man-50",
                                    "50%",
                                    self.manual_fan_pct == 50,
                                    move |this, _, _, cx| {
                                        this.manual_fan_pct = 50u32.clamp(min_p, max_p);
                                        cx.notify();
                                    },
                                    cx,
                                ))
                                .child(self.small_btn(
                                    "man-70",
                                    "70%",
                                    self.manual_fan_pct == 70,
                                    move |this, _, _, cx| {
                                        this.manual_fan_pct = 70u32.clamp(min_p, max_p);
                                        cx.notify();
                                    },
                                    cx,
                                ))
                                .child(self.small_btn(
                                    "man-85",
                                    "85%",
                                    self.manual_fan_pct == 85,
                                    move |this, _, _, cx| {
                                        this.manual_fan_pct = 85u32.clamp(min_p, max_p);
                                        cx.notify();
                                    },
                                    cx,
                                ))
                                .child(self.small_btn(
                                    "man-100",
                                    "100%",
                                    self.manual_fan_pct == 100,
                                    move |this, _, _, cx| {
                                        this.manual_fan_pct = 100u32.clamp(min_p, max_p);
                                        cx.notify();
                                    },
                                    cx,
                                ))
                                .child(self.step_btn(
                                    "man-m5",
                                    "-5%",
                                    move |this, _, _, cx| {
                                        this.manual_fan_pct = this
                                            .manual_fan_pct
                                            .saturating_sub(5)
                                            .clamp(min_p, max_p);
                                        cx.notify();
                                    },
                                    cx,
                                ))
                                .child(self.step_btn(
                                    "man-p5",
                                    "+5%",
                                    move |this, _, _, cx| {
                                        this.manual_fan_pct =
                                            (this.manual_fan_pct + 5).clamp(min_p, max_p);
                                        cx.notify();
                                    },
                                    cx,
                                )),
                        ),
                );
            }
            FanTab::Auto => {
                fan_body = fan_body.child(div().text_xs().text_color(rgb(TEXT_MUTED)).child(
                    "Auto mode hands control back to the GPU's active firmware curve (including 0-RPM fan stop).",
                ));
            }
        }

        let (fan_apply_label, fan_apply_confirmed) = match self.fan_tab {
            FanTab::Firmware => ("Upload to Firmware", "✓ Uploaded"),
            FanTab::Auto => ("Set Auto", "✓ Auto Set"),
            FanTab::Manual => ("Apply Manual", "✓ Applied"),
        };

        let fan_card = div()
            .flex()
            .flex_col()
            .gap(px(7.0))
            .p(px(10.0))
            .rounded(px(10.0))
            .bg(rgb(BG_CARD))
            .border_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("Fan Control"),
                            )
                            .child(self.small_btn(
                                "tab-fw",
                                "Firmware Curve",
                                self.fan_tab == FanTab::Firmware,
                                |this, _, _, cx| {
                                    this.fan_tab = FanTab::Firmware;
                                    cx.notify();
                                },
                                cx,
                            ))
                            .child(self.small_btn(
                                "tab-auto",
                                "Auto",
                                self.fan_tab == FanTab::Auto,
                                |this, _, _, cx| {
                                    this.fan_tab = FanTab::Auto;
                                    cx.notify();
                                },
                                cx,
                            ))
                            .child(self.small_btn(
                                "tab-man",
                                "Manual",
                                self.fan_tab == FanTab::Manual,
                                |this, _, _, cx| {
                                    this.fan_tab = FanTab::Manual;
                                    cx.notify();
                                },
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(self.action_btn(
                                "fan-factory",
                                "Restore Factory",
                                "✓ Restored",
                                |this, _, _, cx| this.restore_factory_curve(cx),
                                cx,
                            ))
                            .child(self.primary_btn(
                                "fan-apply",
                                fan_apply_label,
                                fan_apply_confirmed,
                                |this, _, _, cx| this.apply_fan(cx),
                                cx,
                            )),
                    ),
            )
            .child(fan_body);

        // --- Card 3: Global Framerate Limiter ---
        let fps_display = if self.fps_limit == 0 {
            "Off".to_string()
        } else {
            format!("{} FPS", self.fps_limit)
        };
        let active_fps_display = if self.snap.fps_limit == 0 {
            "Off".to_string()
        } else {
            format!("{} FPS", self.snap.fps_limit)
        };

        let fps_card = div()
            .flex()
            .flex_col()
            .gap(px(7.0))
            .p(px(10.0))
            .rounded(px(10.0))
            .bg(rgb(BG_CARD))
            .border_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child("Global Framerate Limiter (Driver FRL — Anti-Cheat Safe)"),
                    )
                    .child(self.primary_btn(
                        "fps-apply",
                        "Apply FPS Limit",
                        "✓ Applied",
                        |this, _, _, cx| this.apply_fps(cx),
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child(format!("Cap: {fps_display}  (active: {active_fps_display})")),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(4.0))
                            .child(self.small_btn(
                                "fps-off",
                                "Off",
                                self.fps_limit == 0,
                                |this, _, _, cx| {
                                    this.fps_limit = 0;
                                    cx.notify();
                                },
                                cx,
                            ))
                            .child(self.small_btn(
                                "fps-60",
                                "60",
                                self.fps_limit == 60,
                                |this, _, _, cx| {
                                    this.fps_limit = 60;
                                    cx.notify();
                                },
                                cx,
                            ))
                            .child(self.small_btn(
                                "fps-120",
                                "120",
                                self.fps_limit == 120,
                                |this, _, _, cx| {
                                    this.fps_limit = 120;
                                    cx.notify();
                                },
                                cx,
                            ))
                            .child(self.small_btn(
                                "fps-141",
                                "141",
                                self.fps_limit == 141,
                                |this, _, _, cx| {
                                    this.fps_limit = 141;
                                    cx.notify();
                                },
                                cx,
                            ))
                            .child(self.small_btn(
                                "fps-162",
                                "162",
                                self.fps_limit == 162,
                                |this, _, _, cx| {
                                    this.fps_limit = 162;
                                    cx.notify();
                                },
                                cx,
                            ))
                            .child(self.small_btn(
                                "fps-237",
                                "237",
                                self.fps_limit == 237,
                                |this, _, _, cx| {
                                    this.fps_limit = 237;
                                    cx.notify();
                                },
                                cx,
                            ))
                            .child(self.step_btn(
                                "fps-m5",
                                "-5",
                                |this, _, _, cx| {
                                    this.fps_limit = if this.fps_limit <= 25 {
                                        0
                                    } else {
                                        this.fps_limit - 5
                                    };
                                    cx.notify();
                                },
                                cx,
                            ))
                            .child(self.step_btn(
                                "fps-m1",
                                "-1",
                                |this, _, _, cx| {
                                    this.fps_limit = if this.fps_limit <= 20 {
                                        0
                                    } else {
                                        this.fps_limit - 1
                                    };
                                    cx.notify();
                                },
                                cx,
                            ))
                            .child(self.step_btn(
                                "fps-p1",
                                "+1",
                                |this, _, _, cx| {
                                    this.fps_limit = if this.fps_limit == 0 {
                                        60
                                    } else {
                                        (this.fps_limit + 1).min(1000)
                                    };
                                    cx.notify();
                                },
                                cx,
                            ))
                            .child(self.step_btn(
                                "fps-p5",
                                "+5",
                                |this, _, _, cx| {
                                    this.fps_limit = if this.fps_limit == 0 {
                                        60
                                    } else {
                                        (this.fps_limit + 5).min(1000)
                                    };
                                    cx.notify();
                                },
                                cx,
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!(
                                "Pre-Rendered Frames / Low Latency (active: {})",
                                self.snap.low_latency.label()
                            )),
                    )
                    .child(self.toggle_switch(
                        "ll-toggle",
                        if self.low_latency != LowLatencyMode::Off {
                            "On (1 frame)"
                        } else {
                            "Off (App)"
                        },
                        self.low_latency != LowLatencyMode::Off,
                        |this, _, _, cx| {
                            this.low_latency = if this.low_latency == LowLatencyMode::Off {
                                LowLatencyMode::On
                            } else {
                                LowLatencyMode::Off
                            };
                            cx.notify();
                        },
                        cx,
                    )),
            );

        // --- Overlay Settings Card ---
        let current_pos = self.overlay_settings.position;
        let current_scale = self.overlay_settings.scale_pct;
        let hide_on_desktop = self.overlay_settings.hide_on_desktop;

        let pos_btn = |id: &'static str, pos: OverlayPosition, label: &'static str, cx: &mut Context<Self>| {
            let selected = current_pos == pos;
            div()
                .id(id)
                .px(px(if pos.is_bar() { 18.0 } else { 12.0 }))
                .py(px(if pos.is_bar() { 6.0 } else { 8.0 }))
                .rounded(px(6.0))
                .bg(rgb(if selected {
                    ACCENT_SUBTLE_BG
                } else {
                    BG_CARD
                }))
                .border_1()
                .border_color(rgb(if selected { ACCENT } else { BORDER }))
                .hover(move |s| {
                    s.bg(rgb(if selected {
                        ACCENT_SUBTLE_HOVER
                    } else {
                        BG_ELEVATED_HOVER
                    }))
                    .border_color(rgb(ACCENT))
                })
                .cursor_pointer()
                .text_xs()
                .font_weight(if selected {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::MEDIUM
                })
                .text_color(rgb(if selected {
                    ACCENT_TEXT
                } else {
                    TEXT_PRIMARY
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mut next = this.overlay_settings;
                    next.position = pos;
                    this.update_overlay_settings(next, cx);
                }))
                .child(label)
        };

        let scale_row = OVERLAY_SCALE_OPTIONS.into_iter().fold(
            div().flex().items_center().gap(px(6.0)),
            |row, pct| {
                let active = current_scale == pct;
                let id = match pct {
                    100 => "overlay-scale-100",
                    125 => "overlay-scale-125",
                    150 => "overlay-scale-150",
                    175 => "overlay-scale-175",
                    _ => "overlay-scale-200",
                };
                row.child(self.small_btn(
                    id,
                    format!("{pct}%"),
                    active,
                    move |this, _, _, cx| {
                        let mut next = this.overlay_settings;
                        next.scale_pct = pct;
                        this.update_overlay_settings(next, cx);
                    },
                    cx,
                ))
            },
        );

        let overlay_card = div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .p(px(16.0))
            .rounded(px(10.0))
            .bg(rgb(BG_CARD))
            .border_1()
            .border_color(rgb(BORDER))
            // Status header + visibility toggle
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .child("Performance Overlay (ETW)"),
                                    )
                                    .child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(rgb(if self.overlay_running {
                                                ACCENT_SUBTLE_BG
                                            } else {
                                                BG_ELEVATED
                                            }))
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(if self.overlay_running {
                                                ACCENT_TEXT
                                            } else {
                                                TEXT_MUTED
                                            }))
                                            .child(if !self.overlay_running {
                                                "Stopped"
                                            } else if self.overlay_visible {
                                                "Running · Visible"
                                            } else {
                                                "Running · Hidden"
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_MUTED))
                                    .child("Anti-cheat-safe DxgKrnl ETW HUD · Hotkey: Ctrl+Shift+O · Requires Borderless or Fullscreen Optimizations."),
                            ),
                    )
                    .child(self.small_btn(
                        "overlay-vis-toggle",
                        if !self.overlay_running {
                            "Start Overlay"
                        } else if self.overlay_visible {
                            "Hide Overlay"
                        } else {
                            "Show Overlay"
                        },
                        self.overlay_running && self.overlay_visible,
                        |this, _, _, cx| this.toggle_overlay_visibility(cx),
                        cx,
                    )),
            )
            // Screen Position preview (4 corners + Top Bar + Bottom Bar)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("Screen Position"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_MUTED))
                                    .child("Corners show the full card · Top / Bottom show a 1-line bar"),
                            ),
                    )
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .h(px(210.0))
                            .p(px(14.0))
                            .rounded(px(10.0))
                            .bg(rgb(BG_WINDOW))
                            .border_1()
                            .border_color(rgb(BORDER))
                            .flex()
                            .flex_col()
                            .justify_between()
                            // Top row: Top-Left, Top Bar, Top-Right
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(pos_btn("overlay-pos-tl", OverlayPosition::TopLeft, "Top-Left", cx))
                                    .child(pos_btn(
                                        "overlay-pos-topbar",
                                        OverlayPosition::TopBar,
                                        "Top Bar (1-Line)",
                                        cx,
                                    ))
                                    .child(pos_btn("overlay-pos-tr", OverlayPosition::TopRight, "Top-Right", cx)),
                            )
                            // Center label
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .text_color(rgb(0x475569))
                                    .child(format!(
                                        "Primary Display Preview · {} ({}%)",
                                        current_pos.label(),
                                        current_scale
                                    )),
                            )
                            // Bottom row: Bottom-Left, Bottom Bar, Bottom-Right
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(pos_btn("overlay-pos-bl", OverlayPosition::BottomLeft, "Bottom-Left", cx))
                                    .child(pos_btn(
                                        "overlay-pos-bottombar",
                                        OverlayPosition::BottomBar,
                                        "Bottom Bar (1-Line)",
                                        cx,
                                    ))
                                    .child(pos_btn("overlay-pos-br", OverlayPosition::BottomRight, "Bottom-Right", cx)),
                            ),
                    ),
            )
            // Size selector
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("Overlay Size"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_MUTED))
                                    .child("Scales both card and bar layouts immediately"),
                            ),
                    )
                    .child(scale_row),
            )
            // Hide on desktop toggle
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("Hide on Desktop"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_MUTED))
                                    .child("Auto-hide when no active ETW 3D process is selected"),
                            ),
                    )
                    .child(self.small_btn(
                        "overlay-hide-desktop",
                        if hide_on_desktop { "On" } else { "Off" },
                        hide_on_desktop,
                        |this, _, _, cx| {
                            let mut next = this.overlay_settings;
                            next.hide_on_desktop = !next.hide_on_desktop;
                            this.update_overlay_settings(next, cx);
                        },
                        cx,
                    )),
            );

        // --- Main Navigation Tab Bar (refined elevated segmented bar with subtle green underline) ---
        let main_tab_btn =
            |id: &'static str, label: &'static str, tab: MainTab, cx: &mut Context<Self>| {
                let active = self.main_tab == tab;
                div()
                    .id(id)
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(rgb(if active { BG_ELEVATED } else { BG_CARD }))
                    .border_b_2()
                    .border_color(if active {
                        rgb(ACCENT)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |s| {
                        s.bg(rgb(if active {
                            BG_ELEVATED
                        } else {
                            BG_ELEVATED_HOVER
                        }))
                        .text_color(rgb(TEXT_PRIMARY))
                    })
                    .cursor_pointer()
                    .text_xs()
                    .font_weight(if active {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::MEDIUM
                    })
                    .text_color(rgb(if active { TEXT_PRIMARY } else { TEXT_MUTED }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.commit_focused_input();
                        this.main_tab = tab;
                        cx.notify();
                    }))
                    .child(label)
            };

        let main_tabs = div()
            .flex()
            .items_center()
            .w_full()
            .p(px(3.0))
            .gap(px(4.0))
            .rounded(px(8.0))
            .bg(rgb(BG_CARD))
            .border_1()
            .border_color(rgb(BORDER))
            .child(main_tab_btn(
                "main-tab-perf",
                "Performance",
                MainTab::Performance,
                cx,
            ))
            .child(main_tab_btn(
                "main-tab-fans",
                "Fan Control",
                MainTab::Fans,
                cx,
            ))
            .child(main_tab_btn(
                "main-tab-fps",
                "Framerate Limiter",
                MainTab::Framerate,
                cx,
            ))
            .child(main_tab_btn(
                "main-tab-overlay",
                "Overlay",
                MainTab::Overlay,
                cx,
            ));

        let active_tab_content = match self.main_tab {
            MainTab::Performance => oc_card,
            MainTab::Fans => fan_card,
            MainTab::Framerate => fps_card,
            MainTab::Overlay => overlay_card,
        };

        // --- Footer Status Bar (always pinned at bottom) ---
        let status_color = if self.status_is_err { DANGER } else { ACCENT };
        let footer = div()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .px(px(12.0))
            .py(px(7.0))
            .rounded(px(8.0))
            .bg(rgb(BG_CARD))
            .border_1()
            .border_color(rgb(BORDER))
            .text_xs()
            .text_color(rgb(status_color))
            .child(self.status_msg.clone());

        div()
            .id("nvctl-root")
            .relative()
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .size_full()
            .gap(px(8.0))
            .p(px(12.0))
            .bg(rgb(BG_WINDOW))
            .text_color(rgb(TEXT_PRIMARY))
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if let Some(idx) = this.dragging_point {
                    this.update_dragged_point(idx, ev.position);
                    cx.notify();
                }
                if let Some(field) = this.dragging_slider {
                    this.update_dragged_slider(field, ev.position);
                    cx.notify();
                }
                if this.vf_drag.is_some() {
                    this.update_vf_drag(ev.position);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    let mut changed = false;
                    if this.dragging_point.is_some() {
                        this.dragging_point = None;
                        changed = true;
                    }
                    if this.dragging_slider.is_some() {
                        this.dragging_slider = None;
                        changed = true;
                    }
                    if this.vf_drag.is_some() {
                        this.vf_drag = None;
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                }),
            )
            .child(header)
            .child(telemetry_row)
            .child(main_tabs)
            .child(
                div()
                    .id("tab-content-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(active_tab_content),
            )
            .child(footer)
            .when_some(preset_popover, |el, popover| el.child(popover))
    }
}

pub fn run_gui(gpu_index: u32) -> Result<()> {
    // Query the Windows Scheduled Task status on a worker thread in parallel with NVML/NVAPI init
    // so `schtasks.exe` (~33 ms) adds zero startup latency.
    let startup_probe = std::thread::spawn(startup::is_enabled);
    let gpu = Arc::new(Mutex::new(GpuController::open(gpu_index)?));
    let startup_enabled = startup_probe.join().unwrap_or(false);

    gpui_platform::application().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(920.0), px(860.0)), cx);
        let gpu_for_win = gpu.clone();
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("nvctl — GPU Control".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                if let Ok(wh) = HasWindowHandle::window_handle(window) {
                    if let RawWindowHandle::Win32(h) = wh.as_raw() {
                        icon::apply_window_icon(HWND(h.hwnd.get() as *mut c_void));
                    }
                }
                cx.new(|cx| NvCtlView::new(gpu_for_win, startup_enabled, cx))
            },
        )
        .detach();
        cx.activate(true);
    });

    Ok(())
}
