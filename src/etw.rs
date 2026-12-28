use anyhow::{Result, anyhow};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, EVENT_CONTROL_CODE_ENABLE_PROVIDER,
    EVENT_RECORD, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, EnableTraceEx2, OpenTraceW, PROCESS_TRACE_MODE_EVENT_RECORD,
    PROCESS_TRACE_MODE_REAL_TIME, PROCESSTRACE_HANDLE, PROPERTY_DATA_DESCRIPTOR, ProcessTrace,
    StartTraceW, TRACE_LEVEL_INFORMATION, TdhGetProperty, WNODE_FLAG_TRACED_GUID,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::core::{GUID, PCWSTR, PWSTR};

const SESSION_NAME: &str = "nvctl-present-etw";

// Microsoft-Windows-DXGI {CA11C036-0102-4A2D-A6AD-F03CFED5D3C9}
const GUID_DXGI: GUID = GUID::from_values(
    0xCA11_C036,
    0x0102,
    0x4A2D,
    [0xA6, 0xAD, 0xF0, 0x3C, 0xFE, 0xD5, 0xD3, 0xC9],
);
// Microsoft-Windows-D3D9 {783ACA0A-790E-4D7F-8451-AA850511C6B9}
const GUID_D3D9: GUID = GUID::from_values(
    0x783A_CA0A,
    0x790E,
    0x4D7F,
    [0x84, 0x51, 0xAA, 0x85, 0x05, 0x11, 0xC6, 0xB9],
);
// Microsoft-Windows-DxgKrnl {802EC45A-1E99-4B83-9920-87C98277BA9D}
const GUID_DXGKRNL: GUID = GUID::from_values(
    0x802E_C45A,
    0x1E99,
    0x4B83,
    [0x99, 0x20, 0x87, 0xC9, 0x82, 0x77, 0xBA, 0x9D],
);
// NVIDIA Reflex / PC Latency Stats {0D216F06-82A6-4D49-BC4F-8F38AE56EFAB}
// Emits SIMULATION_START (marker=0) once per real game-rendered frame (never for DLSS-G frames).
const GUID_NV_PCL: GUID = GUID::from_values(
    0x0D21_6F06,
    0x82A6,
    0x4D49,
    [0xBC, 0x4F, 0x8F, 0x38, 0xAE, 0x56, 0xEF, 0xAB],
);

#[derive(Debug, Clone, Default)]
pub struct FrameMetrics {
    /// Output / Displayed FPS (includes DLSS/FSR Frame Generation frames when active)
    pub displayed_fps: f32,
    /// Real / Game-rendered FPS (application Present cadence)
    pub real_fps: f32,
    /// True when displayed FPS significantly exceeds real FPS (Frame Generation detected)
    pub framegen_active: bool,
    pub avg_ms: f32,
    pub low_1pct_fps: f32,
    pub api_hint: &'static str,
    pub frametimes_ms: Vec<f32>,
}

struct StreamRing {
    last_qpc: i64,
    last_event_qpc: i64,
    frametimes_ms: VecDeque<f32>,
    smoothed_fps: f32,
}

impl StreamRing {
    fn new() -> Self {
        Self {
            last_qpc: 0,
            last_event_qpc: 0,
            frametimes_ms: VecDeque::with_capacity(480),
            smoothed_fps: 0.0,
        }
    }

    fn clear(&mut self) {
        self.last_qpc = 0;
        self.last_event_qpc = 0;
        self.frametimes_ms.clear();
        self.smoothed_fps = 0.0;
    }

    fn push(&mut self, qpc: i64, qpc_freq: f64, min_dt_ms: f32) {
        if self.last_qpc > 0 {
            if qpc <= self.last_qpc {
                return;
            }
            let dt_ms = (((qpc - self.last_qpc) as f64) / qpc_freq * 1000.0) as f32;
            if dt_ms < min_dt_ms {
                return;
            }
            if dt_ms < 1000.0 {
                if self.frametimes_ms.len() >= 480 {
                    self.frametimes_ms.pop_front();
                }
                self.frametimes_ms.push_back(dt_ms);
            }
        }
        self.last_qpc = qpc;
        self.last_event_qpc = qpc;
    }

    fn is_fresh(&self, now_qpc: i64, qpc_freq: f64) -> bool {
        if self.last_event_qpc == 0 || self.frametimes_ms.len() < 2 {
            return false;
        }
        let age_ms = ((now_qpc - self.last_event_qpc) as f64 / qpc_freq) * 1000.0;
        age_ms <= 1500.0
    }

    /// Computes stabilized 1-second rolling FPS, avg frametime, and 1% low FPS.
    fn stats(&mut self, now_qpc: i64, qpc_freq: f64) -> (f32, f32, f32) {
        if !self.is_fresh(now_qpc, qpc_freq) {
            self.smoothed_fps = 0.0;
            return (0.0, 0.0, 0.0);
        }

        // 1-second rolling window for rock-steady FPS even under DLSS Frame Gen
        let mut sum_ms = 0.0f32;
        let mut count = 0usize;
        for &ft in self.frametimes_ms.iter().rev() {
            sum_ms += ft;
            count += 1;
            if sum_ms >= 1000.0 {
                break;
            }
        }
        let avg_ms = if count > 0 { sum_ms / count as f32 } else { 0.0 };
        let raw_fps = if avg_ms > 0.01 { 1000.0 / avg_ms } else { 0.0 };

        // Gentle EMA smoothing to prevent jittery digits while remaining responsive
        let fps = if self.smoothed_fps < 1.0 || (raw_fps - self.smoothed_fps).abs() > 25.0 {
            raw_fps
        } else {
            self.smoothed_fps * 0.35 + raw_fps * 0.65
        };
        self.smoothed_fps = fps;

        // 1% low FPS = 99th percentile frametime over the ring buffer
        let mut sorted: Vec<f32> = self.frametimes_ms.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let p99_idx = ((sorted.len() as f32 * 0.99).ceil() as usize)
            .saturating_sub(1)
            .min(sorted.len().saturating_sub(1));
        let p99_ms = sorted[p99_idx];
        let low_1pct = if p99_ms > 0.01 { 1000.0 / p99_ms } else { 0.0 };

        (fps, avg_ms, low_1pct)
    }

    fn recent_history(&self, max_len: usize) -> Vec<f32> {
        let len = self.frametimes_ms.len().min(max_len);
        self.frametimes_ms
            .iter()
            .skip(self.frametimes_ms.len() - len)
            .copied()
            .collect()
    }
}

struct FrameTracker {
    pid: u32,
    api_hint: &'static str,
    /// Application-level Present stream (DXGI Present_Start / D3D9 Present)
    app_stream: StreamRing,
    /// Kernel hardware display flip streams keyed by (VidPnSourceId, LayerIndex) so unrelated
    /// MPO planes (such as our own 4 Hz overlay or DWM) and other monitors never contaminate
    /// the game's display flip cadence.
    flip_streams: HashMap<(u32, u32), StreamRing>,
    /// NVIDIA Reflex PCL SIMULATION_START stream -> exact Real / Internal game FPS (excludes DLSS-G)
    pcl_stream: StreamRing,
}

impl FrameTracker {
    fn new() -> Self {
        Self {
            pid: 0,
            api_hint: "",
            app_stream: StreamRing::new(),
            flip_streams: HashMap::new(),
            pcl_stream: StreamRing::new(),
        }
    }

    fn reset_for_pid(&mut self, pid: u32) {
        self.pid = pid;
        self.api_hint = "";
        self.app_stream.clear();
        self.flip_streams.clear();
        self.pcl_stream.clear();
    }

    fn push_app(&mut self, pid: u32, qpc: i64, hint: &'static str, qpc_freq: f64) {
        if pid != self.pid {
            self.reset_for_pid(pid);
        }
        if !hint.is_empty() {
            self.api_hint = hint;
        }
        self.app_stream.push(qpc, qpc_freq, 0.2);
    }

    fn push_pcl_sim_start(&mut self, pid: u32, qpc: i64, qpc_freq: f64) {
        if pid != self.pid {
            self.reset_for_pid(pid);
        }
        // SIMULATION_START fires once per real rendered frame
        self.pcl_stream.push(qpc, qpc_freq, 1.0);
    }

    /// Hardware display flips (`MMIOFlip*`) fire in kernel DPC context (any PID).
    /// Partition them by `(vidpn_source_id, layer_index)` while the target game is actively
    /// presenting so separate MPO planes (e.g. our overlay) never inflate the game's flip rate.
    fn push_hw_flip(&mut self, qpc: i64, vidpn: u32, layer: u32, qpc_freq: f64) {
        if self.pid == 0 || !self.app_stream.is_fresh(qpc, qpc_freq) {
            return;
        }
        if !self.flip_streams.contains_key(&(vidpn, layer)) && self.flip_streams.len() >= 16 {
            return;
        }
        self.flip_streams
            .entry((vidpn, layer))
            .or_insert_with(StreamRing::new)
            .push(qpc, qpc_freq, 1.0);
    }

    fn snapshot(&mut self, now_qpc: i64, qpc_freq: f64) -> FrameMetrics {
        let app_fresh = self.app_stream.is_fresh(now_qpc, qpc_freq);
        let pcl_fresh = self.pcl_stream.is_fresh(now_qpc, qpc_freq);

        let (app_fps, app_ms, app_1pct) = self.app_stream.stats(now_qpc, qpc_freq);
        let (pcl_fps, _, _) = self.pcl_stream.stats(now_qpc, qpc_freq);

        // Pick the dominant (highest-FPS) fresh hardware flip plane
        let mut best_flip: Option<(f32, f32, f32, Vec<f32>)> = None;
        for ring in self.flip_streams.values_mut() {
            if ring.is_fresh(now_qpc, qpc_freq) {
                let (fps, ms, low1) = ring.stats(now_qpc, qpc_freq);
                if best_flip.as_ref().map_or(true, |b| fps > b.0) {
                    best_flip = Some((fps, ms, low1, ring.recent_history(120)));
                }
            }
        }
        let flip_fresh = best_flip.is_some();
        let flip_fps = best_flip.as_ref().map_or(0.0, |b| b.0);

        if !app_fresh {
            return FrameMetrics {
                api_hint: self.api_hint,
                ..Default::default()
            };
        }

        // Real / internal game FPS: use NVIDIA Reflex PCL SIMULATION_START when available
        // (exact 1x base game rate even under DLSS 2x/3x/4x Frame Generation), else app_fps.
        let real_fps = if pcl_fresh && pcl_fps >= 5.0 {
            pcl_fps
        } else {
            app_fps
        };

        // Detect Frame Generation (displayed output cadence significantly exceeds real game cadence).
        let fg_from_flip = flip_fresh && real_fps >= 10.0 && flip_fps > real_fps * 1.25;
        let fg_from_app = pcl_fresh && pcl_fps >= 10.0 && app_fps > pcl_fps * 1.25;
        let framegen_active = fg_from_flip || fg_from_app;

        // Only prefer the hardware flip stream when Frame Generation is actually active
        // (captures generated output frames and smooths bursty CPU Present submissions).
        // For normal rendering (no FG), PID-filtered app_stream is exact and immune to
        // unrelated DWM / overlay / multi-plane flips.
        let use_flip = fg_from_flip && flip_fps >= app_fps * 0.85;
        let (displayed_fps, avg_ms, low_1pct_fps, frametimes_ms) = if use_flip {
            best_flip.unwrap()
        } else {
            (
                app_fps,
                app_ms,
                app_1pct,
                self.app_stream.recent_history(120),
            )
        };

        FrameMetrics {
            displayed_fps,
            real_fps,
            framegen_active,
            avg_ms,
            low_1pct_fps,
            api_hint: self.api_hint,
            frametimes_ms,
        }
    }
}

struct SharedEtwState {
    target_pid: AtomicU32,
    running: AtomicBool,
    qpc_freq: f64,
    tracker: Mutex<FrameTracker>,
}

static ETW_STATE: OnceLock<Arc<SharedEtwState>> = OnceLock::new();

fn qpc_frequency() -> f64 {
    let mut freq = 10_000_000i64;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    (freq.max(1)) as f64
}

fn qpc_now() -> i64 {
    let mut now = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut now);
    }
    now
}

// Null-terminated UTF-16 property names for TdhGetProperty on DxgKrnl MMIOFlip* events
const PROP_VIDPN_SOURCE_ID: &[u16] = &[
    b'V' as u16, b'i' as u16, b'd' as u16, b'P' as u16, b'n' as u16, b'S' as u16, b'o' as u16,
    b'u' as u16, b'r' as u16, b'c' as u16, b'e' as u16, b'I' as u16, b'd' as u16, 0,
];
const PROP_LAYER_INDEX: &[u16] = &[
    b'L' as u16, b'a' as u16, b'y' as u16, b'e' as u16, b'r' as u16, b'I' as u16, b'n' as u16,
    b'd' as u16, b'e' as u16, b'x' as u16, 0,
];
const PROP_PLANE_INDEX: &[u16] = &[
    b'P' as u16, b'l' as u16, b'a' as u16, b'n' as u16, b'e' as u16, b'I' as u16, b'n' as u16,
    b'd' as u16, b'e' as u16, b'x' as u16, 0,
];

unsafe fn read_tdh_u32(record: *const EVENT_RECORD, prop_name: &[u16]) -> Option<u32> {
    let desc = [PROPERTY_DATA_DESCRIPTOR {
        PropertyName: prop_name.as_ptr() as u64,
        ArrayIndex: u32::MAX,
        Reserved: 0,
    }];
    let mut buf = [0u8; 4];
    let rc = unsafe { TdhGetProperty(record, None, &desc, &mut buf) };
    if rc == 0 {
        Some(u32::from_le_bytes(buf))
    } else {
        None
    }
}

unsafe extern "system" fn etw_event_callback(record: *mut EVENT_RECORD) {
    if record.is_null() {
        return;
    }
    let Some(state) = ETW_STATE.get() else {
        return;
    };
    if !state.running.load(Ordering::Relaxed) {
        return;
    }

    let hdr = unsafe { &(*record).EventHeader };
    let target = state.target_pid.load(Ordering::Relaxed);
    if target == 0 {
        return;
    }

    let prov = hdr.ProviderId;
    let eid = hdr.EventDescriptor.Id;

    // Hardware MMIO display flips fire in kernel/DPC context (ProcessId is System/interrupted thread,
    // NOT the game's PID), so do NOT filter them by hdr.ProcessId. Instead partition by
    // (VidPnSourceId, LayerIndex) so unrelated MPO planes / monitors don't contaminate the game.
    if prov == GUID_DXGKRNL && matches!(eid, 116 | 259 | 386) {
        let vidpn = unsafe { read_tdh_u32(record, PROP_VIDPN_SOURCE_ID) }.unwrap_or(0);
        let layer = if eid == 116 {
            0
        } else {
            unsafe {
                read_tdh_u32(record, PROP_LAYER_INDEX)
                    .or_else(|| read_tdh_u32(record, PROP_PLANE_INDEX))
            }
            .unwrap_or(0)
        };
        if let Ok(mut tr) = state.tracker.lock() {
            tr.push_hw_flip(hdr.TimeStamp, vidpn, layer, state.qpc_freq);
        }
        return;
    }

    if hdr.ProcessId != target {
        return;
    }

    if prov == GUID_NV_PCL {
        // NVIDIA Reflex PCLStats TraceLogging payload: first 4 bytes = u32 marker (0 = SIMULATION_START),
        // followed by u64 frame_id (12+ bytes total).
        let rec = unsafe { &*record };
        if rec.UserDataLength >= 12 && !rec.UserData.is_null() {
            let marker = unsafe { std::ptr::read_unaligned(rec.UserData as *const u32) };
            if marker == 0 {
                if let Ok(mut tr) = state.tracker.lock() {
                    tr.push_pcl_sim_start(hdr.ProcessId, hdr.TimeStamp, state.qpc_freq);
                }
            }
        }
        return;
    }

    if prov == GUID_DXGI && (eid == 42 || eid == 55) {
        if let Ok(mut tr) = state.tracker.lock() {
            tr.push_app(hdr.ProcessId, hdr.TimeStamp, "DXGI", state.qpc_freq);
        }
    } else if prov == GUID_D3D9 && eid == 1 {
        if let Ok(mut tr) = state.tracker.lock() {
            tr.push_app(hdr.ProcessId, hdr.TimeStamp, "DX9", state.qpc_freq);
        }
    } else if prov == GUID_DXGKRNL && eid == 184 {
        if let Ok(mut tr) = state.tracker.lock() {
            if !tr.app_stream.is_fresh(hdr.TimeStamp, state.qpc_freq) {
                tr.push_app(hdr.ProcessId, hdr.TimeStamp, "DxgKrnl", state.qpc_freq);
            }
        }
    }
}

pub struct PresentTracer {
    state: Arc<SharedEtwState>,
    session_handle: CONTROLTRACE_HANDLE,
    trace_handle: PROCESSTRACE_HANDLE,
    worker: Option<JoinHandle<()>>,
}

impl PresentTracer {
    pub fn start() -> Result<Self> {
        let state = ETW_STATE
            .get_or_init(|| {
                Arc::new(SharedEtwState {
                    target_pid: AtomicU32::new(0),
                    running: AtomicBool::new(false),
                    qpc_freq: qpc_frequency(),
                    tracker: Mutex::new(FrameTracker::new()),
                })
            })
            .clone();

        state.running.store(true, Ordering::SeqCst);

        let mut session_name_wide: Vec<u16> = SESSION_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        // Stop any stale session left over from a previous crash
        let _ = stop_named_session(&session_name_wide);

        let props_size =
            std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + session_name_wide.len() * 2 + 64;
        let mut buf = vec![0u8; props_size];
        let props = buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
        unsafe {
            (*props).Wnode.BufferSize = props_size as u32;
            (*props).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
            (*props).Wnode.ClientContext = 1; // QPC timestamps
            (*props).LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
            (*props).BufferSize = 64;
            (*props).MinimumBuffers = 4;
            (*props).MaximumBuffers = 16;
            (*props).FlushTimer = 1;
            (*props).LoggerNameOffset = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() as u32;
        }

        let mut session_handle = CONTROLTRACE_HANDLE::default();
        let rc = unsafe {
            StartTraceW(
                &mut session_handle,
                PCWSTR(session_name_wide.as_ptr()),
                props,
            )
        };
        if rc != ERROR_SUCCESS && rc != ERROR_ALREADY_EXISTS {
            state.running.store(false, Ordering::SeqCst);
            return Err(anyhow!(
                "ETW StartTraceW failed (Win32 error {}) — run as Administrator for FPS/frametime tracking",
                rc.0
            ));
        }

        // Enable DXGI, D3D9, and DxgKrnl (keyword 0x1 = Base for Flip/MMIOFlip/Present)
        unsafe {
            let _ = EnableTraceEx2(
                session_handle,
                &GUID_DXGI,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                TRACE_LEVEL_INFORMATION as u8,
                u64::MAX,
                0,
                0,
                None,
            );
            let _ = EnableTraceEx2(
                session_handle,
                &GUID_D3D9,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                TRACE_LEVEL_INFORMATION as u8,
                u64::MAX,
                0,
                0,
                None,
            );
            let _ = EnableTraceEx2(
                session_handle,
                &GUID_DXGKRNL,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                TRACE_LEVEL_INFORMATION as u8,
                0x1, // Base keyword: covers Flip (168), MMIOFlip (116/259/386), FlipMPO (252), Present (184)
                0,
                0,
                None,
            );
            let _ = EnableTraceEx2(
                session_handle,
                &GUID_NV_PCL,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                5, // TRACE_LEVEL_VERBOSE (required by TraceLogging PCLStatsEvent)
                u64::MAX,
                0,
                0,
                None,
            );
        }

        let mut logfile = EVENT_TRACE_LOGFILEW::default();
        logfile.LoggerName = PWSTR(session_name_wide.as_mut_ptr());
        logfile.Anonymous1.ProcessTraceMode =
            PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
        logfile.Anonymous2.EventRecordCallback = Some(etw_event_callback);

        let trace_handle = unsafe { OpenTraceW(&mut logfile) };
        if trace_handle.Value == u64::MAX {
            let _ = stop_named_session(&session_name_wide);
            state.running.store(false, Ordering::SeqCst);
            return Err(anyhow!("ETW OpenTraceW failed"));
        }

        let handle_val = trace_handle.Value;
        let worker = thread::spawn(move || {
            let h = PROCESSTRACE_HANDLE { Value: handle_val };
            unsafe {
                let _ = ProcessTrace(&[h], None, None);
            }
        });

        Ok(Self {
            state,
            session_handle,
            trace_handle,
            worker: Some(worker),
        })
    }

    pub fn set_target_pid(&self, pid: u32) {
        let prev = self.state.target_pid.swap(pid, Ordering::Relaxed);
        if prev != pid {
            if let Ok(mut tr) = self.state.tracker.lock() {
                tr.reset_for_pid(pid);
            }
        }
    }

    pub fn snapshot(&self) -> FrameMetrics {
        let now = qpc_now();
        self.state
            .tracker
            .lock()
            .map(|mut tr| tr.snapshot(now, self.state.qpc_freq))
            .unwrap_or_default()
    }

    pub fn stop(&self) {
        self.state.running.store(false, Ordering::SeqCst);
        let session_name_wide: Vec<u16> = SESSION_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let _ = stop_named_session(&session_name_wide);
    }
}

impl Drop for PresentTracer {
    fn drop(&mut self) {
        self.stop();
        unsafe {
            let _ = CloseTrace(self.trace_handle);
        }
        let _ = self.session_handle;
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

fn stop_named_session(session_name_wide: &[u16]) -> WIN32_ERROR {
    let props_size =
        std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + session_name_wide.len() * 2 + 64;
    let mut buf = vec![0u8; props_size];
    let props = buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
    unsafe {
        (*props).Wnode.BufferSize = props_size as u32;
        (*props).LoggerNameOffset = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() as u32;
        ControlTraceW(
            CONTROLTRACE_HANDLE::default(),
            PCWSTR(session_name_wide.as_ptr()),
            props,
            EVENT_TRACE_CONTROL_STOP,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_rendering_ignores_overlay_flips_and_uses_app_stream() {
        let mut tr = FrameTracker::new();
        let freq = 10_000_000.0; // 10 MHz QPC
        let pid = 1234;
        // 185 FPS game (~5.4054 ms per frame) over 1.2s
        let dt_game = (freq / 185.0) as i64;
        let dt_overlay = (freq / 4.0) as i64; // 4 Hz overlay on MPO layer 1
        let mut t = 1_000_000i64;
        let end = t + (freq * 1.2) as i64;
        let mut next_overlay = t + (freq * 0.0025) as i64;

        while t <= end {
            tr.push_app(pid, t, "DXGI", freq);
            // Game flip on (0, 0)
            tr.push_hw_flip(t + 1000, 0, 0, freq);
            // Extra unseparated noise on (0, 0) shouldn't matter for non-FG since app_stream is used
            if t >= next_overlay {
                tr.push_hw_flip(next_overlay, 0, 1, freq);
                next_overlay += dt_overlay;
            }
            t += dt_game;
        }

        let snap = tr.snapshot(end + 1000, freq);
        assert!(!snap.framegen_active);
        assert!(
            (snap.displayed_fps - 185.0).abs() < 1.0,
            "expected ~185 FPS, got {}",
            snap.displayed_fps
        );
    }

    #[test]
    fn framegen_uses_dominant_flip_plane_without_overlay_contamination() {
        let mut tr = FrameTracker::new();
        let freq = 10_000_000.0;
        let pid = 5678;
        // 60 FPS real game (PCL + DXGI), 120 FPS displayed flips on layer 0, 4 Hz overlay on layer 1
        let dt_flip = (freq / 120.0) as i64;
        let dt_overlay = (freq / 4.0) as i64;
        let mut t = 1_000_000i64;
        let end = t + (freq * 1.2) as i64;
        let mut next_overlay = t + (freq * 0.003) as i64;
        let mut idx = 0usize;

        while t <= end {
            if idx % 2 == 0 {
                tr.push_app(pid, t, "DXGI", freq);
                tr.push_pcl_sim_start(pid, t, freq);
            }
            tr.push_hw_flip(t + 500, 0, 0, freq);
            if t >= next_overlay {
                tr.push_hw_flip(next_overlay, 0, 1, freq);
                next_overlay += dt_overlay;
            }
            t += dt_flip;
            idx += 1;
        }

        let snap = tr.snapshot(end + 1000, freq);
        assert!(snap.framegen_active);
        assert!(
            (snap.real_fps - 60.0).abs() < 1.0,
            "expected ~60 real FPS, got {}",
            snap.real_fps
        );
        assert!(
            (snap.displayed_fps - 120.0).abs() < 1.0,
            "expected ~120 displayed FPS (no +4 overlay inflation), got {}",
            snap.displayed_fps
        );
    }
}
