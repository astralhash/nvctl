use crate::autotune::{self, AutoTuneConfig, AutoTuneEvent, AutoTuneTarget};
use crate::fallback::{self, GuardDecision};
use crate::gpu::GpuController;
use crate::nvapi::{FanCurvePoint, FanMode, LowLatencyMode};
use crate::profile::{self, Profile, SavedFanMode};
use crate::startup;
use anyhow::{Result, anyhow};
use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "nvctl",
    about = "Lightweight GPU overclocking, firmware fan curve, and global FPS limiter (CLI + GPUI)",
    version
)]
pub struct Cli {
    /// GPU index (0-based)
    #[arg(long, default_value_t = 0)]
    pub gpu: u32,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Launch the GPUI desktop interface (default when no subcommand is given)
    Gui,
    /// Launch only the transparent performance overlay HUD (toggle with Ctrl+Shift+O)
    Overlay {
        /// Start hidden on the desktop and auto-show when the first fullscreen 3D app starts
        #[arg(long)]
        wait_for_3d: bool,
    },
    /// Show live GPU telemetry, offsets, fan status, firmware curve, and FPS limit
    Status,
    /// Set GPU core offset, memory offset, voltage boost %, max clock cap, and/or power limit
    Oc {
        /// Core clock offset in MHz (e.g. 150 or -50)
        #[arg(long, allow_hyphen_values = true)]
        core: Option<i32>,
        /// Memory clock offset in MHz (e.g. 500)
        #[arg(long, allow_hyphen_values = true)]
        mem: Option<i32>,
        /// Power limit in Watts (e.g. 180)
        #[arg(long)]
        power: Option<u32>,
        /// Core voltage boost percentage (0-100%)
        #[arg(long)]
        voltage: Option<u32>,
        /// Optional max core boost clock cap in MHz for undervolting (0 = unlock)
        #[arg(long)]
        max_clock: Option<u32>,
        /// Reset core/mem offsets, voltage boost, max clock cap, and power limit to defaults
        #[arg(long)]
        reset: bool,
    },
    /// Iteratively auto-tune OC or V/F undervolt using FurMark (steps up, logs every run, backs off on crash)
    Autotune {
        /// What to tune: core, mem, both, or efficiency (V/F undervolt / power save)
        #[arg(long, value_enum, default_value_t = AutoTuneTargetArg::Core)]
        target: AutoTuneTargetArg,
        /// Duration of each FurMark stress run in seconds
        #[arg(long, default_value_t = 10)]
        duration: u32,
        /// Core clock increment per step in MHz
        #[arg(long, default_value_t = 15)]
        core_step: i32,
        /// Memory clock increment per step in MHz
        #[arg(long, default_value_t = 100)]
        mem_step: i32,
        /// Number of steps to back off after a crash/instability
        #[arg(long, default_value_t = 2)]
        backoff: i32,
        /// Core voltage boost % (0-100) to apply during OC auto-tune (ignored in efficiency mode)
        #[arg(long)]
        voltage: Option<u32>,
        /// Target boost clock % of baseline for efficiency / V/F undervolt mode (70-100, default 98)
        #[arg(long, default_value_t = 98)]
        eff_clock_pct: u32,
        /// Path to furmark.exe (auto-detected if omitted)
        #[arg(long)]
        furmark: Option<PathBuf>,
        /// Recover & apply scaled-back safe offsets if a previous run hard-crashed the PC
        #[arg(long)]
        recover: bool,
    },
    /// Configure GPU fan control (firmware 3-point curve, auto, or manual %)
    Fan {
        #[command(subcommand)]
        action: FanAction,
    },
    /// Set global driver framerate limiter (FRL) and Low Latency Mode
    Fps {
        /// Target FPS (20-1000) or 'off' / 0 to disable
        #[arg(value_name = "FPS_OR_OFF")]
        limit: Option<String>,
        /// Optional Low Latency Mode (off, on)
        #[arg(long, value_enum)]
        low_latency: Option<LowLatencyArg>,
    },
    /// Save, load, or apply a named profile
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// Enable, disable, or check elevated apply-at-startup Windows Scheduled Task
    Startup {
        #[command(subcommand)]
        action: StartupAction,
    },
}

#[derive(Subcommand, Debug)]
pub enum StartupAction {
    /// Create an elevated logon scheduled task to apply a saved profile at startup
    Enable {
        #[arg(default_value = "default")]
        profile: String,
    },
    /// Remove the startup scheduled task
    Disable,
    /// Show whether the startup scheduled task is enabled
    Status,
}

#[derive(Subcommand, Debug)]
pub enum FanAction {
    /// Upload a 3-point fan curve directly to GPU firmware (persists after exit)
    /// Example: nvctl fan firmware 55:30 75:60 85:90
    Firmware {
        /// Point 1 as TEMP:SPEED (e.g. 55:30)
        p1: String,
        /// Point 2 as TEMP:SPEED (e.g. 75:60)
        p2: String,
        /// Point 3 as TEMP:SPEED (e.g. 85:90)
        p3: String,
    },
    /// Restore factory firmware fan curve backup (if captured) and switch to Auto mode
    Reset,
    /// Switch fans to Auto / firmware curve mode
    Auto,
    /// Lock fans to a fixed manual speed percentage (0-100)
    Manual { speed_pct: u32 },
}

#[derive(Subcommand, Debug)]
pub enum ProfileAction {
    /// Save current GPU settings to a profile
    Save {
        #[arg(default_value = "default")]
        name: String,
    },
    /// Load and apply a saved profile
    Apply {
        #[arg(default_value = "default")]
        name: String,
        /// Startup auto-apply mode (runs post-apply GPU stability verification)
        #[arg(long)]
        startup: bool,
        /// Bypass active auto-fallback protection and apply performance settings anyway
        #[arg(long)]
        force: bool,
    },
    /// Print a saved profile
    Show {
        #[arg(default_value = "default")]
        name: String,
    },
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum AutoTuneTargetArg {
    Core,
    Mem,
    Both,
    Efficiency,
}

impl From<AutoTuneTargetArg> for AutoTuneTarget {
    fn from(v: AutoTuneTargetArg) -> Self {
        match v {
            AutoTuneTargetArg::Core => AutoTuneTarget::Core,
            AutoTuneTargetArg::Mem => AutoTuneTarget::Memory,
            AutoTuneTargetArg::Both => AutoTuneTarget::CoreAndMem,
            AutoTuneTargetArg::Efficiency => AutoTuneTarget::Efficiency,
        }
    }
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum LowLatencyArg {
    Off,
    On,
    Ultra,
}

impl From<LowLatencyArg> for LowLatencyMode {
    fn from(v: LowLatencyArg) -> Self {
        match v {
            LowLatencyArg::Off => LowLatencyMode::Off,
            LowLatencyArg::On => LowLatencyMode::On,
            LowLatencyArg::Ultra => LowLatencyMode::Ultra,
        }
    }
}

fn open_gpu_with_retry(gpu_index: u32, retries: u32) -> Result<GpuController> {
    let mut last_err = None;
    for attempt in 0..=retries {
        match GpuController::open(gpu_index) {
            Ok(gpu) => return Ok(gpu),
            Err(e) => {
                last_err = Some(e);
                if attempt < retries {
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("Failed to open GPU {gpu_index}")))
}

pub fn run_cli(gpu_index: u32, cmd: Command) -> Result<()> {
    // On logon / wake-from-sleep, the NVIDIA driver may need a moment before NVML/NVAPI respond.
    let gpu = if matches!(cmd, Command::Profile { action: ProfileAction::Apply { .. } }) {
        match open_gpu_with_retry(gpu_index, 5) {
            Ok(g) => g,
            Err(e) => {
                profile::write_apply_log(&format!("ERROR: Failed to open GPU on apply: {e}"));
                return Err(e);
            }
        }
    } else {
        GpuController::open(gpu_index)?
    };

    // Capture factory firmware curve backup on first run if available (fast non-DRS query)
    if let Ok(snap) = gpu.snapshot_fast() {
        if let Some(curve) = snap.firmware_curve {
            let _ = profile::ensure_factory_backup(curve);
        }
    }

    match cmd {
        Command::Gui | Command::Overlay { .. } => unreachable!("handled in main"),
        Command::Status => {
            let s = gpu.snapshot()?;
            let t = &s.telemetry;
            println!("{} (Driver {})", t.name, t.driver_version);
            println!(
                "  Admin:      {}",
                if s.is_admin { "yes" } else { "no (needed for OC/power writes)" }
            );
            println!(
                "  Temp/Util:  {}°C | GPU {}% | Mem {}%",
                t.temp_c, t.gpu_util_pct, t.mem_util_pct
            );
            println!(
                "  Clocks:     Core {} MHz (offset {:+} MHz, range {}..{}) | Mem {} MHz (offset {:+} MHz, range {}..{})",
                t.core_clock_mhz,
                t.core_offset.current_mhz,
                t.core_offset.min_mhz,
                t.core_offset.max_mhz,
                t.mem_clock_mhz,
                t.mem_offset.current_mhz,
                t.mem_offset.min_mhz,
                t.mem_offset.max_mhz,
            );
            println!(
                "  Power:      {:.1} W / {} W (default {} W, range {}..{} W)",
                t.power_draw_w,
                t.power_limit.current_w,
                t.power_limit.default_w,
                t.power_limit.min_w,
                t.power_limit.max_w
            );
            println!(
                "  Voltage:    {} mV (Core Voltage Boost: {}%)",
                s.core_voltage_mv, s.voltage_boost_pct
            );
            let perf_cap = crate::nvml::interpret_perf_cap(
                t.perf_cap_reasons,
                t.gpu_util_pct,
                t.core_clock_mhz,
                0,
                t.power_draw_w,
                t.power_limit.current_w,
                t.power_limit.max_w,
            );
            println!(
                "  PerfCap:    {} ({})",
                perf_cap.short_label, perf_cap.title
            );
            for f in &s.fans {
                println!(
                    "  Fan #{}:     {}% ({} RPM, range {}..{} RPM) [{:?}]",
                    f.cooler_id, f.speed_pct, f.rpm, f.min_rpm, f.max_rpm, f.mode
                );
            }
            if let Some(c) = s.firmware_curve {
                println!(
                    "  FW Curve:   {}°C:{}%  ->  {}°C:{}%  ->  {}°C:{}%  (HW limits: {}..{}% / {}..{} RPM)",
                    c[0].temp_c,
                    c[0].speed_pct,
                    c[1].temp_c,
                    c[1].speed_pct,
                    c[2].temp_c,
                    c[2].speed_pct,
                    s.fan_limits.min_pct,
                    s.fan_limits.max_pct,
                    s.fan_limits.min_rpm,
                    s.fan_limits.max_rpm,
                );
            }
            println!(
                "  FPS Limit:  {} | Low Latency: {}",
                if s.fps_limit == 0 {
                    "Off".to_string()
                } else {
                    format!("{} FPS", s.fps_limit)
                },
                s.low_latency.label()
            );
        }
        Command::Oc {
            core,
            mem,
            power,
            voltage,
            max_clock,
            reset,
        } => {
            if reset {
                let snap = gpu.snapshot()?;
                gpu.set_core_offset(0)?;
                gpu.set_mem_offset(0)?;
                let _ = gpu.set_core_voltage_boost_pct(0);
                let _ = gpu.set_max_core_clock(0);
                if snap.telemetry.power_limit.default_w > 0 {
                    gpu.set_power_limit_w(snap.telemetry.power_limit.default_w)?;
                }
                let _ = fallback::clear_fallback();
                println!("Reset core offset, memory offset, voltage boost, clock cap, and power limit to defaults.");
                return Ok(());
            }
            if core.is_none()
                && mem.is_none()
                && power.is_none()
                && voltage.is_none()
                && max_clock.is_none()
            {
                return Err(anyhow!(
                    "Specify --core, --mem, --power, --voltage, --max-clock, or --reset"
                ));
            }
            if let Some(c) = core {
                gpu.set_core_offset(c)?;
                println!("Set core clock offset to {:+} MHz", c);
            }
            if let Some(m) = mem {
                gpu.set_mem_offset(m)?;
                println!("Set memory clock offset to {:+} MHz", m);
            }
            if let Some(p) = power {
                gpu.set_power_limit_w(p)?;
                println!("Set power limit to {} W", p);
            }
            if let Some(v) = voltage {
                gpu.set_core_voltage_boost_pct(v)?;
                println!("Set core voltage boost to {}%", v.min(100));
            }
            if let Some(mc) = max_clock {
                gpu.set_max_core_clock(mc)?;
                if mc == 0 {
                    println!("Unlocked max core clock ceiling.");
                } else {
                    println!("Capped max core boost clock to {} MHz.", mc);
                }
            }
        }
        Command::Autotune {
            target,
            duration,
            core_step,
            mem_step,
            backoff,
            voltage,
            eff_clock_pct,
            furmark,
            recover,
        } => {
            if recover {
                if let Some((c, m, vb, cap, msg)) = autotune::recover_from_crash_state() {
                    let _ = gpu.set_core_offset(c);
                    let _ = gpu.set_mem_offset(m);
                    let _ = gpu.set_core_voltage_boost_pct(vb);
                    let _ = gpu.set_max_core_clock(cap);
                    println!("{msg}");
                } else {
                    println!("No interrupted auto-tune crash state found.");
                }
                return Ok(());
            }
            let snap = gpu.snapshot()?;
            let mut cfg = AutoTuneConfig::default();
            cfg.target = target.into();
            cfg.duration_sec = duration.max(3);
            cfg.core_step_mhz = core_step.max(5);
            cfg.mem_step_mhz = mem_step.max(25);
            cfg.backoff_steps = backoff.max(1);
            cfg.voltage_boost_pct = voltage.unwrap_or(snap.voltage_boost_pct).min(100);
            cfg.eff_clock_pct = eff_clock_pct.clamp(70, 100);
            if let Some(p) = furmark {
                cfg.furmark_path = p;
            }

            let gpu_arc = Arc::new(Mutex::new(gpu));
            let cancel = Arc::new(AtomicBool::new(false));
            let summary = autotune::run_autotune(gpu_arc, cfg, cancel, |ev| match ev {
                AutoTuneEvent::Status(s) => println!("{s}"),
                AutoTuneEvent::StepFinished(r) => {
                    println!(
                        "  [{:11}] core {:+4} | mem {:+5} | cap {:4} | {} | avg {:3} FPS | peak {} MHz / {} mV / {}°C / {:.0}W | {}",
                        r.phase,
                        r.core_offset_mhz,
                        r.mem_offset_mhz,
                        r.max_core_clock_mhz,
                        if r.passed { "PASS" } else { "FAIL" },
                        r.avg_fps.unwrap_or(0),
                        r.peak_clock_mhz,
                        r.peak_voltage_mv,
                        r.peak_temp_c,
                        r.peak_power_w,
                        r.note
                    );
                }
            })?;
            println!(
                "\nAuto-tune finished: Core {:+} MHz, Mem {:+} MHz, Max Cap {} MHz, Voltage Boost {}%",
                summary.stable_core_mhz,
                summary.stable_mem_mhz,
                summary.max_core_clock_mhz,
                summary.voltage_boost_pct,
            );
            if let (Some(bw), Some(fw)) = (summary.baseline_power_w, summary.final_power_w) {
                let saved = bw - fw;
                let pct = if bw > 0.1 { (saved / bw) * 100.0 } else { 0.0 };
                println!(
                    "  Power: {:.1} W -> {:.1} W ({:+.1} W / {:.1}% saved) | FPS: {:?} -> {:?}",
                    bw, fw, -saved, pct, summary.baseline_fps, summary.final_fps
                );
            }
            println!("  Log:   {}", summary.log_path.display());
        }
        Command::Fan { action } => match action {
            FanAction::Firmware { p1, p2, p3 } => {
                let curve = [parse_point(&p1)?, parse_point(&p2)?, parse_point(&p3)?];
                gpu.set_firmware_fan_curve(curve)?;
                println!(
                    "Uploaded firmware fan curve: {}°C:{}% -> {}°C:{}% -> {}°C:{}%",
                    curve[0].temp_c,
                    curve[0].speed_pct,
                    curve[1].temp_c,
                    curve[1].speed_pct,
                    curve[2].temp_c,
                    curve[2].speed_pct
                );
            }
            FanAction::Reset => {
                gpu.set_fans_auto()?;
                if let Some(factory) = profile::load_factory_backup() {
                    gpu.set_firmware_fan_curve(factory)?;
                    println!(
                        "Restored factory firmware curve ({}°C:{}% -> {}°C:{}% -> {}°C:{}%) and Auto mode.",
                        factory[0].temp_c,
                        factory[0].speed_pct,
                        factory[1].temp_c,
                        factory[1].speed_pct,
                        factory[2].temp_c,
                        factory[2].speed_pct
                    );
                } else {
                    println!("Switched fans to Auto mode (no factory curve backup found).");
                }
            }
            FanAction::Auto => {
                gpu.set_fans_auto()?;
                println!("Switched fans to Auto / firmware curve mode.");
            }
            FanAction::Manual { speed_pct } => {
                gpu.set_fans_manual(speed_pct)?;
                println!("Set fans to Manual {}%.", speed_pct.clamp(0, 100));
            }
        },
        Command::Fps { limit, low_latency } => {
            if limit.is_none() && low_latency.is_none() {
                let s = gpu.snapshot()?;
                println!(
                    "Global FPS Limit: {} | Low Latency Mode: {}",
                    if s.fps_limit == 0 {
                        "Off".to_string()
                    } else {
                        format!("{} FPS", s.fps_limit)
                    },
                    s.low_latency.label()
                );
                return Ok(());
            }
            if let Some(val) = limit {
                let fps = if val.eq_ignore_ascii_case("off") {
                    0
                } else {
                    val.parse::<u32>()
                        .map_err(|_| anyhow!("Invalid FPS value '{val}' (use 20-1000 or 'off')"))?
                };
                gpu.set_fps_limit(fps)?;
                if fps == 0 {
                    println!("Disabled global FPS limit.");
                } else {
                    println!("Set global driver FPS limit to {} FPS.", fps);
                }
            }
            if let Some(ll) = low_latency {
                let mode: LowLatencyMode = ll.into();
                gpu.set_low_latency_mode(mode)?;
                println!("Set global Low Latency Mode to {}.", mode.label());
            }
        }
        Command::Profile { action } => match action {
            ProfileAction::Save { name } => {
                let s = gpu.snapshot()?;
                let preserved_max_clock = profile::load_profile(&name)
                    .or_else(|_| profile::load_profile("default"))
                    .map(|existing| existing.max_core_clock_mhz)
                    .unwrap_or(0);
                let fan_mode = match GpuController::active_fan_mode(&s.fans) {
                    FanMode::Manual => SavedFanMode::Manual,
                    FanMode::Auto => {
                        if s.firmware_curve.is_some() {
                            SavedFanMode::Firmware
                        } else {
                            SavedFanMode::Auto
                        }
                    }
                };
                let manual_fan_pct = s.fans.first().map(|f| f.speed_pct);
                let p = Profile {
                    core_offset_mhz: s.telemetry.core_offset.current_mhz,
                    mem_offset_mhz: s.telemetry.mem_offset.current_mhz,
                    power_limit_w: Some(s.telemetry.power_limit.current_w),
                    voltage_boost_pct: s.voltage_boost_pct,
                    max_core_clock_mhz: preserved_max_clock,
                    fan_mode: Some(fan_mode),
                    firmware_fan_curve: s.firmware_curve,
                    manual_fan_pct,
                    fps_limit: s.fps_limit,
                    low_latency: s.low_latency,
                    overlay_enabled: crate::overlay::OverlaySingletonGuard::is_running(),
                };
                let path = profile::save_profile(&name, &p)?;
                let _ = fallback::clear_fallback();
                println!("Saved profile '{}' to {}", name, path.display());
            }
            ProfileAction::Apply {
                name,
                startup: is_startup,
                force,
            } => {
                let p = match profile::load_profile(&name) {
                    Ok(p) => p,
                    Err(e) => {
                        profile::write_apply_log(&format!("ERROR: Failed to load profile '{name}': {e}"));
                        return Err(e);
                    }
                };
                let default_w = gpu
                    .snapshot_fast()
                    .map(|s| s.telemetry.power_limit.default_w)
                    .unwrap_or(0);
                let has_perf = p.has_performance_overrides(default_w);

                if force {
                    let _ = fallback::clear_fallback();
                } else if has_perf {
                    match fallback::check_before_apply() {
                        GuardDecision::Fallback {
                            reason,
                            already_active,
                            tripped_summary,
                        } => {
                            if !already_active {
                                let _ = fallback::trip_fallback(&name, &p, default_w, reason.clone());
                            }
                            let safe = p.with_stock_performance(default_w);
                            let _ = profile::apply_profile(&gpu, &safe);
                            let summary = tripped_summary
                                .unwrap_or_else(|| fallback::format_perf_summary(&p, default_w));
                            let msg = format!(
                                "Auto-fallback active for '{}' (skipped {}): {}. Reverted performance settings to stock. Use '--force' or apply safer settings to re-enable.",
                                name, summary, reason
                            );
                            profile::write_apply_log(&format!("FALLBACK: {msg}"));
                            println!("{msg}");
                            return Ok(());
                        }
                        GuardDecision::BypassShiftHeld => {
                            let safe = p.with_stock_performance(default_w);
                            let _ = profile::apply_profile(&gpu, &safe);
                            let msg = format!(
                                "Shift key held: bypassed performance settings for '{}' and kept stock clocks.",
                                name
                            );
                            profile::write_apply_log(&format!("BYPASS: {msg}"));
                            println!("{msg}");
                            return Ok(());
                        }
                        GuardDecision::Proceed => {
                            let _ = fallback::arm_before_apply(&name, &p, default_w);
                        }
                    }
                }

                let mut errs = profile::apply_profile(&gpu, &p);
                if !errs.is_empty() {
                    // Retry once after a short delay in case the driver was still initializing on boot/wake
                    std::thread::sleep(Duration::from_secs(2));
                    errs = profile::apply_profile(&gpu, &p);
                }

                if !force && has_perf {
                    let _ = fallback::mark_apply_finished();
                    if is_startup {
                        if let Err(reason) = fallback::verify_stability_blocking(
                            &gpu,
                            fallback::STABILITY_WINDOW_SECS,
                        ) {
                            let safe = p.with_stock_performance(default_w);
                            let _ = profile::apply_profile(&gpu, &safe);
                            let _ = fallback::trip_fallback(&name, &p, default_w, reason.clone());
                            let msg = format!(
                                "Auto-fallback triggered for '{}': {}. Reverted performance settings to stock.",
                                name, reason
                            );
                            profile::write_apply_log(&format!("FALLBACK: {msg}"));
                            println!("{msg}");
                            return Ok(());
                        }
                    }
                    let _ = fallback::confirm_stable();
                }

                if errs.is_empty() {
                    println!("Applied profile '{}'.", name);
                } else {
                    println!("Applied profile '{}' with warnings:", name);
                    for e in errs {
                        println!("  - {e}");
                    }
                }
            }
            ProfileAction::Show { name } => {
                let p = profile::load_profile(&name)?;
                println!("{}", serde_json::to_string_pretty(&p)?);
            }
        },
        Command::Startup { action } => match action {
            StartupAction::Enable { profile } => {
                let msg = startup::enable(&profile)?;
                println!("{msg}");
            }
            StartupAction::Disable => {
                let msg = startup::disable()?;
                println!("{msg}");
            }
            StartupAction::Status => {
                println!(
                    "Startup task: {}",
                    if startup::is_enabled() {
                        "enabled"
                    } else {
                        "disabled"
                    }
                );
                if let Some(st) = fallback::load_state() {
                    if st.fallback_active {
                        let reason = st
                            .fallback_reason
                            .as_deref()
                            .unwrap_or("previous crash or reboot");
                        let summary = st
                            .tripped_summary
                            .as_deref()
                            .unwrap_or("saved performance settings");
                        println!(
                            "Auto-fallback: ACTIVE (skipped {} — {}). Apply safer settings or run 'nvctl oc --reset' to clear.",
                            summary, reason
                        );
                    } else {
                        println!("Auto-fallback: armed (no crash/reboot loop detected)");
                    }
                }
            }
        },
    }
    Ok(())
}

fn parse_point(s: &str) -> Result<FanCurvePoint> {
    let (t, sp) = s
        .split_once(':')
        .ok_or_else(|| anyhow!("Invalid curve point '{s}' — expected TEMP:SPEED (e.g. 60:35)"))?;
    let temp_c: u32 = t.parse().map_err(|_| anyhow!("Invalid temperature '{t}'"))?;
    let speed_pct: u32 = sp.parse().map_err(|_| anyhow!("Invalid fan speed '{sp}'"))?;
    Ok(FanCurvePoint { temp_c, speed_pct })
}
