use crate::gpu::GpuController;
use crate::profile;
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AutoTuneTarget {
    Core,
    Memory,
    CoreAndMem,
    Efficiency,
}

impl AutoTuneTarget {
    pub fn label(self) -> &'static str {
        match self {
            Self::Core => "Core OC",
            Self::Memory => "Mem OC",
            Self::CoreAndMem => "Core + Mem",
            Self::Efficiency => "V/F Undervolt",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoTuneConfig {
    pub target: AutoTuneTarget,
    pub furmark_path: PathBuf,
    pub demo: String,
    pub width: u32,
    pub height: u32,
    pub duration_sec: u32,
    pub core_step_mhz: i32,
    pub mem_step_mhz: i32,
    pub backoff_steps: i32,
    pub max_core_mhz: i32,
    pub max_mem_mhz: i32,
    pub voltage_boost_pct: u32,
    /// Target boost clock percentage of baseline for V/F Undervolt / Power Save mode (e.g. 95 = 95%)
    #[serde(default = "default_eff_clock_pct")]
    pub eff_clock_pct: u32,
}

fn default_eff_clock_pct() -> u32 {
    98
}

impl Default for AutoTuneConfig {
    fn default() -> Self {
        Self {
            target: AutoTuneTarget::Core,
            furmark_path: detect_furmark_path().unwrap_or_default(),
            demo: "furmark-vk".to_string(),
            width: 1920,
            height: 1080,
            duration_sec: 10,
            core_step_mhz: 15,
            mem_step_mhz: 100,
            backoff_steps: 2,
            max_core_mhz: 450,
            max_mem_mhz: 2000,
            voltage_boost_pct: 0,
            eff_clock_pct: 98,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepResult {
    pub phase: String,
    pub core_offset_mhz: i32,
    pub mem_offset_mhz: i32,
    pub voltage_boost_pct: u32,
    #[serde(default)]
    pub max_core_clock_mhz: u32,
    pub passed: bool,
    pub avg_fps: Option<u32>,
    pub min_fps: Option<u32>,
    pub peak_clock_mhz: u32,
    pub peak_voltage_mv: u32,
    pub peak_temp_c: u32,
    pub peak_power_w: f32,
    pub elapsed_ms: u64,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoTuneState {
    pub in_progress: bool,
    pub target: AutoTuneTarget,
    pub start_core_mhz: i32,
    pub start_mem_mhz: i32,
    pub last_stable_core_mhz: i32,
    pub last_stable_mem_mhz: i32,
    pub pending_core_mhz: i32,
    pub pending_mem_mhz: i32,
    pub voltage_boost_pct: u32,
    #[serde(default)]
    pub max_core_clock_mhz: u32,
    pub core_step_mhz: i32,
    pub mem_step_mhz: i32,
    pub backoff_steps: i32,
    pub history: Vec<StepResult>,
}

#[derive(Debug, Clone)]
pub struct AutoTuneSummary {
    pub stable_core_mhz: i32,
    pub stable_mem_mhz: i32,
    pub voltage_boost_pct: u32,
    pub max_core_clock_mhz: u32,
    pub baseline_power_w: Option<f32>,
    pub final_power_w: Option<f32>,
    pub baseline_fps: Option<u32>,
    pub final_fps: Option<u32>,
    pub cancelled: bool,
    pub log_path: PathBuf,
}

#[derive(Debug, Clone)]
pub enum AutoTuneEvent {
    Status(String),
    StepFinished(StepResult),
}

pub fn detect_furmark_path() -> Option<PathBuf> {
    // 1. Explicit environment variable override
    if let Ok(env_path) = std::env::var("FURMARK_PATH") {
        let p = PathBuf::from(env_path.trim());
        if p.is_file() {
            return Some(p);
        }
    }

    // 2. Search PATH for furmark.exe
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for exe in ["furmark.exe", "FurMark.exe"] {
                let candidate = dir.join(exe);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    // 3. Common install locations
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(pf) = std::env::var("ProgramFiles") {
        candidates.push(PathBuf::from(&pf).join(r"Geeks3D\FurMark2_x64\furmark.exe"));
        candidates.push(PathBuf::from(&pf).join(r"Geeks3D\Benchmarks\FurMark\FurMark.exe"));
    }
    if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
        candidates.push(PathBuf::from(&pf86).join(r"Geeks3D\FurMark2_x64\furmark.exe"));
        candidates.push(PathBuf::from(&pf86).join(r"Geeks3D\Benchmarks\FurMark\FurMark.exe"));
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(PathBuf::from(&local).join(r"Programs\FurMark\furmark.exe"));
    }
    candidates.push(PathBuf::from(r"C:\PortableApps\FurMark_win64\furmark.exe"));

    candidates.into_iter().find(|p| p.is_file())
}

pub fn state_path() -> Result<PathBuf> {
    Ok(profile::config_dir()?.join("autotune_state.json"))
}

pub fn log_path() -> Result<PathBuf> {
    Ok(profile::config_dir()?.join("autotune.log"))
}

pub fn load_state() -> Option<AutoTuneState> {
    let path = state_path().ok()?;
    let data = fs::read_to_string(path).ok()?;
    serde_json::from_str(&data).ok()
}

fn save_state(state: &AutoTuneState) {
    if let Ok(path) = state_path() {
        if let Ok(json) = serde_json::to_string_pretty(state) {
            let _ = fs::write(path, json);
        }
    }
}

fn append_log(line: &str) {
    if let Ok(path) = log_path() {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let _ = writeln!(f, "[{ts}] {line}");
            let _ = f.flush();
        }
    }
}

/// If a previous auto-tune session hard-crashed/rebooted the system mid-run, computes the
/// safe scaled-back `(core_mhz, mem_mhz, voltage_boost_pct, max_core_clock_mhz, message)`
/// from `autotune_state.json`.
pub fn recover_from_crash_state() -> Option<(i32, i32, u32, u32, String)> {
    let mut st = load_state()?;
    if !st.in_progress {
        return None;
    }
    let safe_core = if st.pending_core_mhz > st.last_stable_core_mhz {
        (st.last_stable_core_mhz - st.core_step_mhz * st.backoff_steps).max(st.start_core_mhz)
    } else {
        st.last_stable_core_mhz
    };
    let safe_mem = if st.pending_mem_mhz > st.last_stable_mem_mhz {
        (st.last_stable_mem_mhz - st.mem_step_mhz * st.backoff_steps).max(st.start_mem_mhz)
    } else {
        st.last_stable_mem_mhz
    };
    let cap_txt = if st.max_core_clock_mhz > 0 {
        format!(" / cap {} MHz", st.max_core_clock_mhz)
    } else {
        String::new()
    };
    let msg = format!(
        "Previous auto-tune crashed at core {:+} / mem {:+} MHz{cap_txt}. Scaled back to safe core {:+} / mem {:+} MHz{cap_txt}.",
        st.pending_core_mhz, st.pending_mem_mhz, safe_core, safe_mem
    );
    st.in_progress = false;
    st.last_stable_core_mhz = safe_core;
    st.last_stable_mem_mhz = safe_mem;
    save_state(&st);
    append_log(&format!("CRASH_RECOVERY: {msg}"));
    Some((
        safe_core,
        safe_mem,
        st.voltage_boost_pct,
        st.max_core_clock_mhz,
        msg,
    ))
}

/// Runs the iterative FurMark auto-tuner synchronously (call from a background thread in GUI).
pub fn run_autotune<F>(
    gpu: Arc<Mutex<GpuController>>,
    cfg: AutoTuneConfig,
    cancel: Arc<AtomicBool>,
    mut on_event: F,
) -> Result<AutoTuneSummary>
where
    F: FnMut(AutoTuneEvent),
{
    if !cfg.furmark_path.is_file() {
        return Err(anyhow!(
            "FurMark 2 not found. Install Geeks3D FurMark 2, add furmark.exe to PATH, set FURMARK_PATH, or pass --furmark <path>."
        ));
    }

    let snap = gpu
        .lock()
        .map_err(|_| anyhow!("GPU lock poisoned"))?
        .snapshot()?;
    if !snap.is_admin {
        return Err(anyhow!(
            "Auto-tune requires Administrator privileges to adjust GPU clocks/voltage"
        ));
    }

    let is_eff = cfg.target == AutoTuneTarget::Efficiency;
    let effective_vboost = if is_eff { 0 } else { cfg.voltage_boost_pct };
    let start_core = if is_eff {
        0
    } else {
        snap.telemetry.core_offset.current_mhz.max(0)
    };
    let start_mem = snap.telemetry.mem_offset.current_mhz.max(0);
    let core_limit = snap.telemetry.core_offset.max_mhz.min(cfg.max_core_mhz);
    let mem_limit = snap.telemetry.mem_offset.max_mhz.min(cfg.max_mem_mhz);

    // Apply requested voltage boost upfront if supported (0% for undervolt/efficiency)
    if let Ok(g) = gpu.lock() {
        let _ = g.set_core_voltage_boost_pct(effective_vboost);
        if !is_eff {
            let _ = g.set_max_core_clock(0);
        }
    }

    let mut state = AutoTuneState {
        in_progress: true,
        target: cfg.target,
        start_core_mhz: start_core,
        start_mem_mhz: start_mem,
        last_stable_core_mhz: start_core,
        last_stable_mem_mhz: start_mem,
        pending_core_mhz: start_core,
        pending_mem_mhz: start_mem,
        voltage_boost_pct: effective_vboost,
        max_core_clock_mhz: 0,
        core_step_mhz: cfg.core_step_mhz.max(5),
        mem_step_mhz: cfg.mem_step_mhz.max(25),
        backoff_steps: cfg.backoff_steps.max(1),
        history: Vec::new(),
    };
    save_state(&state);
    append_log(&format!(
        "=== AUTO-TUNE START target={:?} duration={}s core_step=+{} mem_step=+{} backoff={} voltage={}% eff_clock_pct={}% ===",
        cfg.target,
        cfg.duration_sec,
        state.core_step_mhz,
        state.mem_step_mhz,
        state.backoff_steps,
        effective_vboost,
        cfg.eff_clock_pct
    ));

    let mut baseline_power_w: Option<f32> = None;
    let mut final_power_w: Option<f32> = None;
    let mut baseline_fps: Option<u32> = None;
    let mut final_fps: Option<u32> = None;

    // --- V/F Efficiency / Undervolt Mode ---
    if is_eff && !cancel.load(Ordering::Relaxed) {
        on_event(AutoTuneEvent::Status(format!(
            "Measuring stock baseline ({}s FurMark)…",
            cfg.duration_sec
        )));
        let base = execute_step(&gpu, &cfg, "Baseline", 0, start_mem, 0, effective_vboost, &cancel);
        log_step(&base);
        state.history.push(base.clone());
        on_event(AutoTuneEvent::StepFinished(base.clone()));

        if !base.passed || base.peak_clock_mhz < 800 {
            if !cancel.load(Ordering::Relaxed) {
                return Err(anyhow!("Baseline FurMark run failed: {}", base.note));
            }
        } else {
            baseline_power_w = Some(base.peak_power_w);
            baseline_fps = base.avg_fps;
            let base_mv = base.peak_voltage_mv;
            let pct = cfg.eff_clock_pct.clamp(70, 100);
            // Compute cap from steady-state average clock (not startup boost spike) so the
            // GPU actually hits the clock cap below the power-limit wall and drops wattage.
            let raw_cap = (base.peak_clock_mhz as f32 * (pct as f32 / 100.0)).round() as u32;
            let target_cap = ((raw_cap / 15) * 15).max(1200);
            state.max_core_clock_mhz = target_cap;
            save_state(&state);

            append_log(&format!(
                "EFFICIENCY_BASELINE: steady={}MHz {}mV {:.1}W avg={:?}FPS -> capping clock at {}MHz ({}%)",
                base.peak_clock_mhz, base_mv, base.peak_power_w, base.avg_fps, target_cap, pct
            ));

            // Step core_offset up while holding max_core_clock_mhz near stock (~98%):
            // each +step shifts the V/F curve so the same near-stock clock runs at a lower
            // voltage bin, giving near-100% stock FPS with super-linear power savings!
            let mut cur_core = state.core_step_mhz;
            let mut crashed = false;
            let mut lowest_mv = base_mv;
            let mut lowest_w = base.peak_power_w;
            let mut flat_steps = 0u32;

            while cur_core <= core_limit && !cancel.load(Ordering::Relaxed) {
                state.pending_core_mhz = cur_core;
                save_state(&state);

                on_event(AutoTuneEvent::Status(format!(
                    "V/F Undervolt: Core {:+} MHz @ {} MHz cap ({}s FurMark)…",
                    cur_core, target_cap, cfg.duration_sec
                )));

                let step = execute_step(
                    &gpu,
                    &cfg,
                    "V/F UV",
                    cur_core,
                    start_mem,
                    target_cap,
                    effective_vboost,
                    &cancel,
                );
                let passed = step.passed;
                let step_mv = step.peak_voltage_mv;
                let step_w = step.peak_power_w;
                let step_fps = step.avg_fps;
                log_step(&step);
                state.history.push(step.clone());
                on_event(AutoTuneEvent::StepFinished(step));

                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                if passed {
                    state.last_stable_core_mhz = cur_core;
                    final_power_w = Some(step_w);
                    final_fps = step_fps;
                    save_state(&state);

                    // Only detect VBIOS minimum voltage floor once we have already broken below
                    // the stock power wall (at least 5 W saved) AND neither mV nor W drops for 4 steps.
                    let improved_mv = step_mv > 0 && lowest_mv > 0 && step_mv < lowest_mv;
                    let improved_w = step_w + 1.5 < lowest_w;
                    if improved_mv {
                        lowest_mv = step_mv;
                    }
                    if improved_w {
                        lowest_w = step_w;
                    }
                    if improved_mv || improved_w {
                        flat_steps = 0;
                    } else if base.peak_power_w - step_w >= 5.0 {
                        flat_steps += 1;
                        if flat_steps >= 4 {
                            append_log(&format!(
                                "EFFICIENCY_FLOOR: voltage/power plateaued at {}mV / {:.1}W after Core {:+}MHz",
                                lowest_mv, lowest_w, cur_core
                            ));
                            break;
                        }
                    }
                    cur_core += state.core_step_mhz;
                } else {
                    crashed = true;
                    break;
                }
            }

            if crashed && !cancel.load(Ordering::Relaxed) {
                let safe_core = (state.last_stable_core_mhz
                    - state.core_step_mhz * state.backoff_steps)
                    .max(0);
                on_event(AutoTuneEvent::Status(format!(
                    "V/F unstable at {:+} MHz — backing off to {:+} MHz @ {} MHz cap and verifying…",
                    state.pending_core_mhz, safe_core, target_cap
                )));
                state.last_stable_core_mhz = safe_core;
                state.pending_core_mhz = safe_core;
                save_state(&state);

                let verify = execute_step(
                    &gpu,
                    &cfg,
                    "V/F Verify",
                    safe_core,
                    start_mem,
                    target_cap,
                    effective_vboost,
                    &cancel,
                );
                if verify.passed {
                    final_power_w = Some(verify.peak_power_w);
                    final_fps = verify.avg_fps;
                }
                log_step(&verify);
                state.history.push(verify.clone());
                on_event(AutoTuneEvent::StepFinished(verify));
            }
        }
    }

    let tune_core = matches!(cfg.target, AutoTuneTarget::Core | AutoTuneTarget::CoreAndMem);
    let tune_mem = matches!(cfg.target, AutoTuneTarget::Memory | AutoTuneTarget::CoreAndMem);

    // --- Phase 1: Core OC sweep ---
    if tune_core && !cancel.load(Ordering::Relaxed) {
        let mut cur_core = start_core;
        let mut crashed = false;
        while cur_core <= core_limit && !cancel.load(Ordering::Relaxed) {
            state.pending_core_mhz = cur_core;
            state.pending_mem_mhz = state.last_stable_mem_mhz;
            save_state(&state);

            on_event(AutoTuneEvent::Status(format!(
                "Testing Core {:+} MHz (Mem {:+} MHz, {}s FurMark)…",
                cur_core, state.last_stable_mem_mhz, cfg.duration_sec
            )));

            let step = execute_step(
                &gpu,
                &cfg,
                "Core",
                cur_core,
                state.last_stable_mem_mhz,
                0,
                effective_vboost,
                &cancel,
            );
            let passed = step.passed;
            log_step(&step);
            state.history.push(step.clone());
            on_event(AutoTuneEvent::StepFinished(step));

            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if passed {
                state.last_stable_core_mhz = cur_core;
                save_state(&state);
                cur_core += state.core_step_mhz;
            } else {
                crashed = true;
                break;
            }
        }

        if crashed && !cancel.load(Ordering::Relaxed) {
            let safe_core = (state.last_stable_core_mhz
                - state.core_step_mhz * state.backoff_steps)
                .max(start_core);
            on_event(AutoTuneEvent::Status(format!(
                "Core unstable at {:+} MHz — backing off to {:+} MHz and verifying…",
                state.pending_core_mhz, safe_core
            )));
            state.last_stable_core_mhz = safe_core;
            state.pending_core_mhz = safe_core;
            save_state(&state);

            let verify = execute_step(
                &gpu,
                &cfg,
                "Core Verify",
                safe_core,
                state.last_stable_mem_mhz,
                0,
                effective_vboost,
                &cancel,
            );
            log_step(&verify);
            state.history.push(verify.clone());
            on_event(AutoTuneEvent::StepFinished(verify));
        }
    }

    // --- Phase 2: Memory OC sweep ---
    if tune_mem && !cancel.load(Ordering::Relaxed) {
        let mut cur_mem = start_mem;
        let mut best_fps: u32 = 0;
        let mut crashed = false;
        while cur_mem <= mem_limit && !cancel.load(Ordering::Relaxed) {
            state.pending_core_mhz = state.last_stable_core_mhz;
            state.pending_mem_mhz = cur_mem;
            save_state(&state);

            on_event(AutoTuneEvent::Status(format!(
                "Testing Mem {:+} MHz (Core {:+} MHz, {}s FurMark)…",
                cur_mem, state.last_stable_core_mhz, cfg.duration_sec
            )));

            let mut step = execute_step(
                &gpu,
                &cfg,
                "Memory",
                state.last_stable_core_mhz,
                cur_mem,
                0,
                effective_vboost,
                &cancel,
            );

            // Detect GDDR ECC throttling: if FPS regresses > 5% below peak, memory is unstable
            if step.passed {
                if let Some(fps) = step.avg_fps {
                    if best_fps > 0 && (fps as f32) < (best_fps as f32) * 0.95 {
                        step.passed = false;
                        step.note = format!(
                            "ECC regression: {} FPS vs peak {} FPS",
                            fps, best_fps
                        );
                    } else if fps > best_fps {
                        best_fps = fps;
                    }
                }
            }

            let passed = step.passed;
            log_step(&step);
            state.history.push(step.clone());
            on_event(AutoTuneEvent::StepFinished(step));

            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if passed {
                state.last_stable_mem_mhz = cur_mem;
                save_state(&state);
                cur_mem += state.mem_step_mhz;
            } else {
                crashed = true;
                break;
            }
        }

        if crashed && !cancel.load(Ordering::Relaxed) {
            let safe_mem = (state.last_stable_mem_mhz
                - state.mem_step_mhz * state.backoff_steps)
                .max(start_mem);
            on_event(AutoTuneEvent::Status(format!(
                "Mem unstable at {:+} MHz — backing off to {:+} MHz and verifying…",
                state.pending_mem_mhz, safe_mem
            )));
            state.last_stable_mem_mhz = safe_mem;
            state.pending_mem_mhz = safe_mem;
            save_state(&state);

            let verify = execute_step(
                &gpu,
                &cfg,
                "Mem Verify",
                state.last_stable_core_mhz,
                safe_mem,
                0,
                effective_vboost,
                &cancel,
            );
            log_step(&verify);
            state.history.push(verify.clone());
            on_event(AutoTuneEvent::StepFinished(verify));
        }
    }

    // Apply final stable offsets & clock cap
    if let Ok(g) = gpu.lock() {
        let _ = g.set_core_offset(state.last_stable_core_mhz);
        let _ = g.set_mem_offset(state.last_stable_mem_mhz);
        let _ = g.set_core_voltage_boost_pct(effective_vboost);
        let _ = g.set_max_core_clock(state.max_core_clock_mhz);
    }

    let cancelled = cancel.load(Ordering::Relaxed);
    state.in_progress = false;
    state.pending_core_mhz = state.last_stable_core_mhz;
    state.pending_mem_mhz = state.last_stable_mem_mhz;
    save_state(&state);
    append_log(&format!(
        "=== AUTO-TUNE {} stable_core={:+} MHz stable_mem={:+} MHz cap={} MHz voltage={}% ===",
        if cancelled { "CANCELLED" } else { "COMPLETE" },
        state.last_stable_core_mhz,
        state.last_stable_mem_mhz,
        state.max_core_clock_mhz,
        effective_vboost
    ));

    Ok(AutoTuneSummary {
        stable_core_mhz: state.last_stable_core_mhz,
        stable_mem_mhz: state.last_stable_mem_mhz,
        voltage_boost_pct: effective_vboost,
        max_core_clock_mhz: state.max_core_clock_mhz,
        baseline_power_w,
        final_power_w,
        baseline_fps,
        final_fps,
        cancelled,
        log_path: log_path().unwrap_or_else(|_| PathBuf::from("autotune.log")),
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_step(
    gpu: &Arc<Mutex<GpuController>>,
    cfg: &AutoTuneConfig,
    phase: &str,
    core_mhz: i32,
    mem_mhz: i32,
    max_clock_mhz: u32,
    voltage_boost_pct: u32,
    cancel: &Arc<AtomicBool>,
) -> StepResult {
    // Apply candidate offsets & optional clock cap
    if let Ok(g) = gpu.lock() {
        if let Err(e) = g.set_core_offset(core_mhz) {
            return StepResult {
                phase: phase.to_string(),
                core_offset_mhz: core_mhz,
                mem_offset_mhz: mem_mhz,
                voltage_boost_pct,
                max_core_clock_mhz: max_clock_mhz,
                passed: false,
                avg_fps: None,
                min_fps: None,
                peak_clock_mhz: 0,
                peak_voltage_mv: 0,
                peak_temp_c: 0,
                peak_power_w: 0.0,
                elapsed_ms: 0,
                note: format!("Failed to apply core offset: {e}"),
            };
        }
        if let Err(e) = g.set_mem_offset(mem_mhz) {
            return StepResult {
                phase: phase.to_string(),
                core_offset_mhz: core_mhz,
                mem_offset_mhz: mem_mhz,
                voltage_boost_pct,
                max_core_clock_mhz: max_clock_mhz,
                passed: false,
                avg_fps: None,
                min_fps: None,
                peak_clock_mhz: 0,
                peak_voltage_mv: 0,
                peak_temp_c: 0,
                peak_power_w: 0.0,
                elapsed_ms: 0,
                note: format!("Failed to apply mem offset: {e}"),
            };
        }
        if let Err(e) = g.set_max_core_clock(max_clock_mhz) {
            if max_clock_mhz > 0 {
                return StepResult {
                    phase: phase.to_string(),
                    core_offset_mhz: core_mhz,
                    mem_offset_mhz: mem_mhz,
                    voltage_boost_pct,
                    max_core_clock_mhz: max_clock_mhz,
                    passed: false,
                    avg_fps: None,
                    min_fps: None,
                    peak_clock_mhz: 0,
                    peak_voltage_mv: 0,
                    peak_temp_c: 0,
                    peak_power_w: 0.0,
                    elapsed_ms: 0,
                    note: format!("Failed to apply max clock cap: {e}"),
                };
            }
        }
    }

    let work_dir = cfg
        .furmark_path
        .parent()
        .unwrap_or_else(|| Path::new("."));

    let mut cmd = Command::new(&cfg.furmark_path);
    cmd.current_dir(work_dir)
        .args([
            "--demo",
            &cfg.demo,
            "--width",
            &cfg.width.to_string(),
            "--height",
            &cfg.height.to_string(),
            "--max-time",
            &cfg.duration_sec.to_string(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);

    let started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return StepResult {
                phase: phase.to_string(),
                core_offset_mhz: core_mhz,
                mem_offset_mhz: mem_mhz,
                voltage_boost_pct,
                max_core_clock_mhz: max_clock_mhz,
                passed: false,
                avg_fps: None,
                min_fps: None,
                peak_clock_mhz: 0,
                peak_voltage_mv: 0,
                peak_temp_c: 0,
                peak_power_w: 0.0,
                elapsed_ms: 0,
                note: format!("Failed to launch FurMark: {e}"),
            };
        }
    };

    let timeout = Duration::from_secs(cfg.duration_sec as u64 + 18);
    let warmup = Duration::from_secs(2);
    let mut steady_clock_sum = 0u64;
    let mut steady_volt_sum = 0u64;
    let mut steady_power_sum = 0.0f64;
    let mut steady_samples = 0u64;
    let mut all_clock_sum = 0u64;
    let mut all_volt_sum = 0u64;
    let mut all_power_sum = 0.0f64;
    let mut all_samples = 0u64;
    let mut peak_temp = 0u32;
    let mut thermal_abort = false;
    let mut timed_out = false;

    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let (avg_clock, avg_volt, avg_power) = finalize_telemetry(
                steady_samples,
                steady_clock_sum,
                steady_volt_sum,
                steady_power_sum,
                all_samples,
                all_clock_sum,
                all_volt_sum,
                all_power_sum,
            );
            return StepResult {
                phase: phase.to_string(),
                core_offset_mhz: core_mhz,
                mem_offset_mhz: mem_mhz,
                voltage_boost_pct,
                max_core_clock_mhz: max_clock_mhz,
                passed: false,
                avg_fps: None,
                min_fps: None,
                peak_clock_mhz: avg_clock,
                peak_voltage_mv: avg_volt,
                peak_temp_c: peak_temp,
                peak_power_w: avg_power,
                elapsed_ms: started.elapsed().as_millis() as u64,
                note: "Cancelled by user".to_string(),
            };
        }

        if let Ok(g) = gpu.lock() {
            if let Ok(live) = g.poll_live() {
                all_clock_sum += live.telemetry.core_clock_mhz as u64;
                all_volt_sum += live.core_voltage_mv as u64;
                all_power_sum += live.telemetry.power_draw_w as f64;
                all_samples += 1;
                if started.elapsed() >= warmup {
                    steady_clock_sum += live.telemetry.core_clock_mhz as u64;
                    steady_volt_sum += live.core_voltage_mv as u64;
                    steady_power_sum += live.telemetry.power_draw_w as f64;
                    steady_samples += 1;
                }
                peak_temp = peak_temp.max(live.telemetry.temp_c);
                if live.telemetry.temp_c >= 93 {
                    thermal_abort = true;
                    let _ = child.kill();
                    break;
                }
            }
        }

        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() > timeout {
                    timed_out = true;
                    let _ = child.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(350));
            }
            Err(_) => break,
        }
    }

    let (avg_clock, avg_volt, avg_power) = finalize_telemetry(
        steady_samples,
        steady_clock_sum,
        steady_volt_sum,
        steady_power_sum,
        all_samples,
        all_clock_sum,
        all_volt_sum,
        all_power_sum,
    );

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let output = child.wait_with_output().ok();
    let exit_code = output.as_ref().and_then(|o| o.status.code());
    let stdout = output
        .as_ref()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();

    let (min_fps, avg_fps, frames) = parse_furmark_stats(&stdout);
    let min_expected_ms = (cfg.duration_sec.saturating_sub(2) as u64) * 1000;

    let (passed, note) = if thermal_abort {
        (false, format!("Thermal safety abort ({peak_temp}°C)"))
    } else if timed_out {
        (false, "Timed out (possible GPU hang / TDR)".to_string())
    } else if exit_code != Some(0) {
        (false, format!("FurMark crashed (exit {:?})", exit_code))
    } else if elapsed_ms < min_expected_ms {
        (
            false,
            format!("Exited early ({elapsed_ms}ms < {min_expected_ms}ms)"),
        )
    } else if frames == Some(0) {
        (false, "0 frames rendered".to_string())
    } else {
        (true, "PASS".to_string())
    };

    StepResult {
        phase: phase.to_string(),
        core_offset_mhz: core_mhz,
        mem_offset_mhz: mem_mhz,
        voltage_boost_pct,
        max_core_clock_mhz: max_clock_mhz,
        passed,
        avg_fps,
        min_fps,
        peak_clock_mhz: avg_clock,
        peak_voltage_mv: avg_volt,
        peak_temp_c: peak_temp,
        peak_power_w: avg_power,
        elapsed_ms,
        note,
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_telemetry(
    steady_n: u64,
    steady_clk: u64,
    steady_mv: u64,
    steady_w: f64,
    all_n: u64,
    all_clk: u64,
    all_mv: u64,
    all_w: f64,
) -> (u32, u32, f32) {
    if steady_n > 0 {
        (
            (steady_clk / steady_n) as u32,
            (steady_mv / steady_n) as u32,
            (steady_w / steady_n as f64) as f32,
        )
    } else if all_n > 0 {
        (
            (all_clk / all_n) as u32,
            (all_mv / all_n) as u32,
            (all_w / all_n as f64) as f32,
        )
    } else {
        (0, 0, 0.0)
    }
}

fn log_step(s: &StepResult) {
    let fps_str = match (s.min_fps, s.avg_fps) {
        (Some(mn), Some(av)) => format!("{av} avg ({mn} min) FPS"),
        (None, Some(av)) => format!("{av} avg FPS"),
        _ => "-- FPS".to_string(),
    };
    let cap_str = if s.max_core_clock_mhz > 0 {
        format!(" cap={}MHz", s.max_core_clock_mhz)
    } else {
        String::new()
    };
    append_log(&format!(
        "[{}] core={:+}MHz mem={:+}MHz{cap_str} vboost={}% | {} | {} | peak={}MHz {}mV {}°C {:.0}W | {}ms | {}",
        s.phase,
        s.core_offset_mhz,
        s.mem_offset_mhz,
        s.voltage_boost_pct,
        if s.passed { "PASS" } else { "FAIL" },
        fps_str,
        s.peak_clock_mhz,
        s.peak_voltage_mv,
        s.peak_temp_c,
        s.peak_power_w,
        s.elapsed_ms,
        s.note
    ));
}

/// Parses FurMark 2's `[ Demo Quick Stats ]` stdout block.
pub fn parse_furmark_stats(stdout: &str) -> (Option<u32>, Option<u32>, Option<u32>) {
    let mut min_fps = None;
    let mut avg_fps = None;
    let mut frames = None;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("- FPS (min/avg/max)") {
            if let Some((_, vals)) = rest.split_once(':') {
                let parts: Vec<u32> = vals
                    .split('/')
                    .filter_map(|p| p.trim().parse::<u32>().ok())
                    .collect();
                if parts.len() >= 2 {
                    min_fps = Some(parts[0]);
                    avg_fps = Some(parts[1]);
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("- frames") {
            if let Some((_, val)) = rest.split_once(':') {
                frames = val.trim().parse::<u32>().ok();
            }
        }
    }
    (min_fps, avg_fps, frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_furmark_quick_stats() {
        let sample = "\
[ Demo Quick Stats ]
- demo                 : FurMark (VK) (built-in: YES)
- frames               : 877
- duration             : 3001 ms (0d 00:00:03)
- FPS (min/avg/max)    : 290 / 291 / 294
";
        let (min_fps, avg_fps, frames) = parse_furmark_stats(sample);
        assert_eq!(min_fps, Some(290));
        assert_eq!(avg_fps, Some(291));
        assert_eq!(frames, Some(877));
    }
}
