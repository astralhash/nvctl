use crate::etw::{FrameMetrics, PresentTracer};
use crate::gpu::GpuController;
use crate::metrics::{
    CpuMonitor, ForegroundProcess, inspect_process, is_excluded_process, is_non_3d_fullscreen_app,
    is_window_fullscreen, query_foreground_window,
};
use crate::nvml::{PerfCapSeverity, interpret_perf_cap};
use crate::profile::{self, OverlayPosition, OverlaySettings};
use crate::tray;
use anyhow::Result;
use gpui::{
    App, Bounds, Context, IntoElement, ParentElement, PathBuilder, Render, Styled, Window,
    WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, canvas, div, point,
    prelude::*, px, rgb, rgba, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, POINT, RECT,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    GW_HWNDPREV, GWL_EXSTYLE, GetWindow, GetWindowLongPtrW, HWND_NOTOPMOST, HWND_TOPMOST, SW_HIDE,
    SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT,
};
use windows::core::PCWSTR;

const HUD_TEXT: u32 = 0xe6edf3;
const HUD_MUTED: u32 = 0x9aa4b8;
const HUD_ACCENT: u32 = 0x76b900;
const HUD_CYAN: u32 = 0x38bdf8;
const HUD_WARN: u32 = 0xf59e0b;
const HUD_DANGER: u32 = 0xef4444;

const OVERLAY_W: f32 = 344.0;
const OVERLAY_H: f32 = 228.0;
const BAR_W: f32 = 1060.0;
const BAR_H: f32 = 44.0;
const OVERLAY_MARGIN: f32 = 16.0;
const BAR_TOP_MARGIN: f32 = 8.0;
const GRAPH_W: f32 = 320.0;
const GRAPH_H: f32 = 52.0;

fn primary_monitor_rect() -> RECT {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        if !hmon.0.is_null() {
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                return mi.rcMonitor;
            }
        }
    }
    RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    }
}

fn monitor_rect_for_window(hwnd: HWND) -> Option<RECT> {
    if hwnd.0.is_null() {
        return None;
    }
    unsafe {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if hmon.0.is_null() {
            return None;
        }
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            Some(mi.rcMonitor)
        } else {
            None
        }
    }
}

/// Returns true if `candidate` currently sits higher in Z-order than `reference`.
fn is_window_above(candidate: HWND, reference: HWND) -> bool {
    if candidate.0.is_null() || reference.0.is_null() || candidate == reference {
        return false;
    }
    unsafe {
        let mut cur = reference;
        for _ in 0..64 {
            match GetWindow(cur, GW_HWNDPREV) {
                Ok(prev) if !prev.0.is_null() => {
                    if prev == candidate {
                        return true;
                    }
                    cur = prev;
                }
                _ => break,
            }
        }
    }
    false
}

/// Re-asserts `HWND_TOPMOST` on `overlay_hwnd` without activating it or stealing focus.
/// When `allow_retop_toggle` is true and `fg_hwnd` still sits above the overlay (which can
/// happen in Windows 10/11 FSO/borderless fullscreen when `WS_EX_TOPMOST` is already set),
/// performs a non-activating `HWND_NOTOPMOST` -> `HWND_TOPMOST` Z-order bump.
fn assert_overlay_topmost(
    overlay_hwnd: HWND,
    fg_hwnd: Option<HWND>,
    bounds: Option<(i32, i32, i32, i32)>,
    allow_retop_toggle: bool,
) {
    unsafe {
        let base_flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER;
        if let Some((x, y, w, h)) = bounds {
            let _ = SetWindowPos(overlay_hwnd, Some(HWND_TOPMOST), x, y, w, h, base_flags);
        } else {
            let _ = SetWindowPos(
                overlay_hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                base_flags | SWP_NOMOVE | SWP_NOSIZE,
            );
        }

        if allow_retop_toggle
            && let Some(fg) = fg_hwnd
            && is_window_above(fg, overlay_hwnd)
        {
            let z_flags = base_flags | SWP_NOMOVE | SWP_NOSIZE;
            let _ = SetWindowPos(overlay_hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, z_flags);
            let _ = SetWindowPos(overlay_hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, z_flags);
        }
    }
}

fn compute_physical_bounds(settings: OverlaySettings, scale: f32, mon: RECT) -> (i32, i32, i32, i32) {
    let mon_w = (mon.right - mon.left).max(640);
    let mon_h = (mon.bottom - mon.top).max(480);
    let eff_scale = scale * settings.scale_factor();
    let margin = (OVERLAY_MARGIN * scale).round() as i32;

    if settings.position.is_bar() {
        let max_w = (mon_w - margin * 2).max(420);
        let w = ((BAR_W * eff_scale).round() as i32).min(max_w);
        let h = ((BAR_H * eff_scale).round() as i32).min((mon_h - margin * 2).max(28));
        let edge_m = (BAR_TOP_MARGIN * scale).round() as i32;
        let x = mon.left + (mon_w - w) / 2;
        let y = match settings.position {
            OverlayPosition::BottomBar => mon.bottom - h - edge_m,
            _ => mon.top + edge_m,
        };
        (x, y, w, h)
    } else {
        let w = ((OVERLAY_W * eff_scale).round() as i32).min((mon_w - margin * 2).max(260));
        let h = ((OVERLAY_H * eff_scale).round() as i32).min((mon_h - margin * 2).max(160));
        let (x, y) = match settings.position {
            OverlayPosition::TopLeft => (mon.left + margin, mon.top + margin),
            OverlayPosition::TopRight => (mon.right - w - margin, mon.top + margin),
            OverlayPosition::BottomLeft => (mon.left + margin, mon.bottom - h - margin),
            OverlayPosition::BottomRight => (mon.right - w - margin, mon.bottom - h - margin),
            OverlayPosition::TopBar | OverlayPosition::BottomBar => unreachable!(),
        };
        (x, y, w, h)
    }
}

#[derive(Clone)]
pub struct OverlayHandle {
    hwnd: Arc<AtomicIsize>,
    visible: Arc<AtomicBool>,
    waiting_for_3d: Arc<AtomicBool>,
    user_hidden: Arc<AtomicBool>,
    manual_show: Arc<AtomicBool>,
    scale_bits: Arc<AtomicU32>,
    settings: Arc<Mutex<OverlaySettings>>,
    target_monitor: Arc<Mutex<Option<RECT>>>,
    last_bounds: Arc<Mutex<Option<(i32, i32, i32, i32)>>>,
}

impl OverlayHandle {
    pub fn new() -> Self {
        Self {
            hwnd: Arc::new(AtomicIsize::new(0)),
            visible: Arc::new(AtomicBool::new(false)),
            waiting_for_3d: Arc::new(AtomicBool::new(false)),
            user_hidden: Arc::new(AtomicBool::new(false)),
            manual_show: Arc::new(AtomicBool::new(false)),
            scale_bits: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            settings: Arc::new(Mutex::new(profile::load_overlay_settings())),
            target_monitor: Arc::new(Mutex::new(None)),
            last_bounds: Arc::new(Mutex::new(None)),
        }
    }

    pub fn settings(&self) -> OverlaySettings {
        self.settings
            .lock()
            .map(|s| *s)
            .unwrap_or_default()
    }

    pub fn reload_settings(&self) {
        let prev_hide = self.settings().hide_on_desktop;
        let next = profile::load_overlay_settings();
        if let Ok(mut s) = self.settings.lock() {
            *s = next;
        }
        if next.hide_on_desktop && !prev_hide {
            self.manual_show.store(false, Ordering::SeqCst);
        } else if !next.hide_on_desktop && prev_hide {
            if !self.is_visible() && !self.is_user_hidden() && !self.is_waiting_for_3d() {
                self.apply_window_visibility(true);
            }
        }
        if self.is_visible() {
            let raw = self.hwnd.load(Ordering::SeqCst);
            if raw != 0 {
                let hwnd = HWND(raw as *mut _);
                let bounds = self.physical_bounds();
                if let Ok(mut last) = self.last_bounds.lock() {
                    *last = Some(bounds);
                }
                let fg_hwnd = query_foreground_window().map(|(_, h)| h);
                assert_overlay_topmost(hwnd, fg_hwnd, Some(bounds), true);
            }
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible.load(Ordering::Relaxed)
    }

    pub fn is_waiting_for_3d(&self) -> bool {
        self.waiting_for_3d.load(Ordering::Relaxed)
    }

    pub fn is_user_hidden(&self) -> bool {
        self.user_hidden.load(Ordering::Relaxed)
    }

    pub fn is_manual_show(&self) -> bool {
        self.manual_show.load(Ordering::Relaxed)
    }

    pub fn clear_manual_show(&self) {
        self.manual_show.store(false, Ordering::Relaxed);
    }

    fn set_scale_factor(&self, scale: f32) {
        let s = if scale.is_finite() && scale > 0.25 {
            scale
        } else {
            1.0
        };
        self.scale_bits.store(s.to_bits(), Ordering::Relaxed);
    }

    fn set_target_monitor(&self, mon: Option<RECT>) {
        if let Ok(mut tm) = self.target_monitor.lock() {
            *tm = mon;
        }
    }

    fn physical_bounds(&self) -> (i32, i32, i32, i32) {
        let scale = f32::from_bits(self.scale_bits.load(Ordering::Relaxed));
        let mon = self
            .target_monitor
            .lock()
            .ok()
            .and_then(|m| *m)
            .unwrap_or_else(primary_monitor_rect);
        compute_physical_bounds(self.settings(), scale, mon)
    }

    fn apply_window_visibility(&self, show: bool) {
        self.visible.store(show, Ordering::SeqCst);
        let raw = self.hwnd.load(Ordering::SeqCst);
        if raw != 0 {
            let hwnd = HWND(raw as *mut _);
            unsafe {
                if show {
                    let fg_hwnd = query_foreground_window().and_then(|(_, h)| {
                        if h != hwnd { Some(h) } else { None }
                    });
                    if let Some(fg) = fg_hwnd {
                        if is_window_fullscreen(fg) {
                            self.set_target_monitor(monitor_rect_for_window(fg));
                        }
                    }
                    let bounds = self.physical_bounds();
                    if let Ok(mut last) = self.last_bounds.lock() {
                        *last = Some(bounds);
                    }
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    assert_overlay_topmost(hwnd, fg_hwnd, Some(bounds), true);
                } else {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
        }
    }

    pub fn set_visible(&self, show: bool) {
        // Explicit user show/hide (hotkey, tray click, or GUI toggle) exits deferred startup mode.
        self.waiting_for_3d.store(false, Ordering::SeqCst);
        self.user_hidden.store(!show, Ordering::SeqCst);
        self.manual_show.store(show, Ordering::SeqCst);
        self.apply_window_visibility(show);
    }

    fn set_auto_visible(&self, show: bool) {
        if show {
            self.waiting_for_3d.store(false, Ordering::SeqCst);
            self.user_hidden.store(false, Ordering::SeqCst);
            self.manual_show.store(false, Ordering::SeqCst);
        }
        self.apply_window_visibility(show);
    }

    pub fn toggle(&self) {
        let next = !self.visible.load(Ordering::SeqCst);
        self.set_visible(next);
    }

    /// Re-asserts HWND_TOPMOST and keeps the overlay aligned to the active monitor/resolution
    /// without activating or stealing focus. Only resizes/moves when bounds actually change,
    /// and recovers Z-order if a fullscreen game window moved above the overlay.
    pub fn reassert_topmost_for(&self, fg_hwnd: Option<HWND>, force_z: bool, allow_retop_toggle: bool) {
        if !self.visible.load(Ordering::Relaxed) {
            return;
        }
        let raw = self.hwnd.load(Ordering::Relaxed);
        if raw == 0 {
            return;
        }
        let hwnd = HWND(raw as *mut _);
        let bounds = self.physical_bounds();
        let bounds_changed = self
            .last_bounds
            .lock()
            .map(|mut last| {
                if *last != Some(bounds) {
                    *last = Some(bounds);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(true);

        let fg_above = fg_hwnd.is_some_and(|fg| is_window_above(fg, hwnd));
        if bounds_changed || fg_above || force_z {
            assert_overlay_topmost(
                hwnd,
                fg_hwnd,
                if bounds_changed { Some(bounds) } else { None },
                allow_retop_toggle || fg_above,
            );
        }
    }
}

#[derive(Clone, Default)]
struct OverlayData {
    // GPU
    temp_c: u32,
    gpu_util_pct: u32,
    core_mhz: u32,
    mem_mhz: u32,
    vram_used_mb: u64,
    vram_total_mb: u64,
    power_w: f32,
    power_limit_w: u32,
    power_limit_max_w: u32,
    perf_cap_reasons: u64,
    fan_pct: u32,
    fan_rpm: u32,
    // CPU
    cpu_pct: f32,
    // Foreground app & ETW frames
    fg: ForegroundProcess,
    frames: FrameMetrics,
    etw_status: Option<String>,
}

const OVERLAY_MUTEX_NAME: &str = "Local\\nvctl-overlay-singleton";
const OVERLAY_SHM_NAME: &str = "Local\\nvctl-overlay-live";
const OVERLAY_SHM_MAGIC: u32 = 0x4E56_4C56; // "NVLV"

#[repr(C)]
#[derive(Clone, Copy)]
struct OverlayLiveShared {
    magic: u32,
    timestamp_ms: u64,
    displayed_fps: f32,
    real_fps: f32,
    exe_len: u32,
    exe_name: [u8; 64],
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Zero-disk-I/O Windows named shared memory publisher so the standalone `nvctl overlay`
/// process can stream its live ETW FPS + tracked exe name to the main `nvctl` GUI.
struct OverlayLivePublisher {
    mapping: *mut c_void,
    view: *mut OverlayLiveShared,
}

unsafe impl Send for OverlayLivePublisher {}
unsafe impl Sync for OverlayLivePublisher {}

impl OverlayLivePublisher {
    fn create() -> Option<Self> {
        const PAGE_READWRITE: u32 = 0x04;
        const FILE_MAP_WRITE: u32 = 0x0002;
        const INVALID_HANDLE: *mut c_void = -1isize as *mut c_void;

        let name: Vec<u16> = OVERLAY_SHM_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let k32 = libloading::Library::new("kernel32.dll").ok()?;
            let create_map = k32
                .get::<unsafe extern "system" fn(
                    *mut c_void,
                    *mut c_void,
                    u32,
                    u32,
                    u32,
                    *const u16,
                ) -> *mut c_void>(b"CreateFileMappingW\0")
                .ok()?;
            let map_view = k32
                .get::<unsafe extern "system" fn(*mut c_void, u32, u32, u32, usize) -> *mut c_void>(
                    b"MapViewOfFile\0",
                )
                .ok()?;
            let close_handle = k32
                .get::<unsafe extern "system" fn(*mut c_void) -> i32>(b"CloseHandle\0")
                .ok()?;

            let sz = std::mem::size_of::<OverlayLiveShared>() as u32;
            let mapping = create_map(INVALID_HANDLE, std::ptr::null_mut(), PAGE_READWRITE, 0, sz, name.as_ptr());
            if mapping.is_null() {
                return None;
            }
            let view = map_view(mapping, FILE_MAP_WRITE, 0, 0, sz as usize) as *mut OverlayLiveShared;
            if view.is_null() {
                let _ = close_handle(mapping);
                return None;
            }
            Some(Self { mapping, view })
        }
    }

    fn publish(&self, displayed_fps: f32, real_fps: f32, exe: &str) {
        let mut buf = [0u8; 64];
        let bytes = exe.as_bytes();
        let len = bytes.len().min(buf.len());
        buf[..len].copy_from_slice(&bytes[..len]);
        let snapshot = OverlayLiveShared {
            magic: OVERLAY_SHM_MAGIC,
            timestamp_ms: epoch_ms(),
            displayed_fps,
            real_fps,
            exe_len: len as u32,
            exe_name: buf,
        };
        unsafe {
            std::ptr::write_volatile(self.view, snapshot);
        }
    }
}

impl Drop for OverlayLivePublisher {
    fn drop(&mut self) {
        self.publish(0.0, 0.0, "");
        unsafe {
            if let Ok(k32) = libloading::Library::new("kernel32.dll") {
                if let Ok(unmap) =
                    k32.get::<unsafe extern "system" fn(*const c_void) -> i32>(b"UnmapViewOfFile\0")
                {
                    let _ = unmap(self.view.cast());
                }
                if let Ok(close) =
                    k32.get::<unsafe extern "system" fn(*mut c_void) -> i32>(b"CloseHandle\0")
                {
                    let _ = close(self.mapping);
                }
            }
        }
    }
}

/// Reads the live FPS and tracked executable name published by the running overlay process.
/// Returns `None` if the overlay is not running or no fresh frame data is available.
pub fn read_overlay_live_fps() -> Option<(f32, String)> {
    const FILE_MAP_READ: u32 = 0x0004;
    let name: Vec<u16> = OVERLAY_SHM_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let k32 = libloading::Library::new("kernel32.dll").ok()?;
        let open_map = k32
            .get::<unsafe extern "system" fn(u32, i32, *const u16) -> *mut c_void>(
                b"OpenFileMappingW\0",
            )
            .ok()?;
        let map_view = k32
            .get::<unsafe extern "system" fn(*mut c_void, u32, u32, u32, usize) -> *mut c_void>(
                b"MapViewOfFile\0",
            )
            .ok()?;
        let unmap = k32
            .get::<unsafe extern "system" fn(*const c_void) -> i32>(b"UnmapViewOfFile\0")
            .ok()?;
        let close = k32
            .get::<unsafe extern "system" fn(*mut c_void) -> i32>(b"CloseHandle\0")
            .ok()?;

        let mapping = open_map(FILE_MAP_READ, 0, name.as_ptr());
        if mapping.is_null() {
            return None;
        }
        let sz = std::mem::size_of::<OverlayLiveShared>();
        let view = map_view(mapping, FILE_MAP_READ, 0, 0, sz) as *const OverlayLiveShared;
        if view.is_null() {
            let _ = close(mapping);
            return None;
        }
        let snap = std::ptr::read_volatile(view);
        let _ = unmap(view.cast());
        let _ = close(mapping);

        if snap.magic != OVERLAY_SHM_MAGIC || snap.displayed_fps < 1.0 {
            return None;
        }
        let age = epoch_ms().saturating_sub(snap.timestamp_ms);
        if age > 2500 {
            return None;
        }
        let len = (snap.exe_len as usize).min(snap.exe_name.len());
        let exe = String::from_utf8_lossy(&snap.exe_name[..len]).into_owned();
        Some((snap.displayed_fps, exe))
    }
}

/// Holds a Windows named mutex for the lifetime of the overlay so only one overlay can exist
/// across all `nvctl.exe` processes. Automatically released by Windows on exit or crash.
pub struct OverlaySingletonGuard {
    handle: HANDLE,
}

unsafe impl Send for OverlaySingletonGuard {}
unsafe impl Sync for OverlaySingletonGuard {}

impl OverlaySingletonGuard {
    pub fn try_acquire() -> Option<Self> {
        let name: Vec<u16> = OVERLAY_MUTEX_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let handle = CreateMutexW(None, false, PCWSTR(name.as_ptr())).ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Self { handle })
        }
    }

    /// Non-owning check for whether an overlay process is currently running.
    pub fn is_running() -> bool {
        Self::try_acquire().is_none()
    }
}

impl Drop for OverlaySingletonGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Lazily starts the kernel ETW PresentMon session on first use so `--wait-for-3d` and
/// `hide_on_desktop` idle states incur zero background ETW/DxgKrnl event processing.
struct LazyEtwTracer {
    tracer: Option<Arc<PresentTracer>>,
    err: Option<String>,
    attempted: bool,
}

impl LazyEtwTracer {
    fn new(start_immediately: bool) -> Self {
        let mut s = Self {
            tracer: None,
            err: None,
            attempted: false,
        };
        if start_immediately {
            s.ensure_started();
        }
        s
    }

    fn ensure_started(&mut self) -> Option<Arc<PresentTracer>> {
        if !self.attempted {
            self.attempted = true;
            match PresentTracer::start() {
                Ok(t) => {
                    self.tracer = Some(Arc::new(t));
                    self.err = None;
                }
                Err(e) => {
                    self.tracer = None;
                    self.err = Some(e.to_string());
                }
            }
        }
        self.tracer.clone()
    }

    fn error(&self) -> Option<String> {
        self.err.clone()
    }

    fn stop(&self) {
        if let Some(tr) = &self.tracer {
            tr.stop();
        }
    }
}

struct OverlayView {
    data: OverlayData,
    handle: OverlayHandle,
    settings: OverlaySettings,
    _tracer: Arc<Mutex<LazyEtwTracer>>,
    _singleton: OverlaySingletonGuard,
}

impl OverlayView {
    fn new(
        gpu: Arc<Mutex<GpuController>>,
        handle: OverlayHandle,
        singleton: OverlaySingletonGuard,
        wait_for_3d: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_settings = handle.settings();
        let start_hidden = wait_for_3d || initial_settings.hide_on_desktop;
        // Make this window click-through, topmost, non-activating, and hidden from Alt-Tab
        handle.set_scale_factor(window.scale_factor());
        if let Ok(wh) = window.window_handle() {
            if let RawWindowHandle::Win32(win32) = wh.as_raw() {
                let raw = win32.hwnd.get();
                handle.hwnd.store(raw, Ordering::SeqCst);
                let hwnd = HWND(raw as *mut _);
                let (x, y, w, h) = handle.physical_bounds();
                unsafe {
                    let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                    let new_ex = ex
                        | (WS_EX_TOPMOST.0 as isize)
                        | (WS_EX_TRANSPARENT.0 as isize)
                        | (WS_EX_NOACTIVATE.0 as isize)
                        | (WS_EX_TOOLWINDOW.0 as isize);
                    let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex);
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        x,
                        y,
                        w,
                        h,
                        SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                    );
                    if let Ok(mut last) = handle.last_bounds.lock() {
                        *last = Some((x, y, w, h));
                    }
                    if start_hidden {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                }
            }
        }
        handle.visible.store(!start_hidden, Ordering::SeqCst);
        handle.waiting_for_3d.store(wait_for_3d, Ordering::SeqCst);
        handle.user_hidden.store(false, Ordering::SeqCst);
        handle.manual_show.store(false, Ordering::SeqCst);

        // Defer starting the kernel ETW PresentMon session while hidden on startup
        // (`--wait-for-3d` or `hide_on_desktop`) to avoid background ETW CPU wakeups on desktop.
        let tracer = Arc::new(Mutex::new(LazyEtwTracer::new(!start_hidden)));
        let initial_etw_err = tracer.lock().ok().and_then(|t| t.error());

        // Start the system tray icon + global Ctrl+Shift+O hotkey; when Exit Overlay is clicked,
        // stop ETW cleanly (if started) and exit this standalone overlay process.
        let tracer_for_exit = tracer.clone();
        tray::start_overlay_tray(handle.clone(), move || {
            if let Ok(t) = tracer_for_exit.lock() {
                t.stop();
            }
            std::process::exit(0);
        });

        let tracer_bg = tracer.clone();
        let handle_bg = handle.clone();
        let my_pid = std::process::id();
        let publisher = Arc::new(OverlayLivePublisher::create());

        cx.spawn(async move |this, cx| {
            let cpu_mon = Arc::new(Mutex::new(CpuMonitor::new()));
            let last_fg = Arc::new(Mutex::new(ForegroundProcess::default()));
            let last_seen_pid = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let last_fg_fullscreen = Arc::new(AtomicBool::new(false));
            let mut ticks: u32 = 0;
            let mut no_etw_ticks: u32 = 0;

            const VISIBLE_POLL_INTERVAL: Duration = Duration::from_millis(250);
            const HIDDEN_POLL_INTERVAL: Duration = Duration::from_secs(1);
            const AUTO_HIDE_GRACE_TICKS: u32 = 8; // ~2 seconds without active ETW frames

            loop {
                let poll_interval = if handle_bg.is_visible() {
                    VISIBLE_POLL_INTERVAL
                } else {
                    HIDDEN_POLL_INTERVAL
                };
                cx.background_executor().timer(poll_interval).await;

                // Pause telemetry polling while hidden; if deferred on startup or auto-hidden
                // on desktop, watch for an active ETW / 3D app and auto-show once detected (at 1 Hz).
                if !handle_bg.is_visible() {
                    no_etw_ticks = 0;
                    let hide_on_desktop = handle_bg.settings().hide_on_desktop;
                    if handle_bg.is_user_hidden()
                        || (!handle_bg.is_waiting_for_3d() && !hide_on_desktop)
                    {
                        continue;
                    }
                    let tracer_c = tracer_bg.clone();
                    let fg_c = last_fg.clone();
                    let seen_pid_c = last_seen_pid.clone();
                    let handle_c = handle_bg.clone();

                    let triggered = cx
                        .background_executor()
                        .spawn(async move {
                            let Some((pid, hwnd)) = query_foreground_window() else {
                                return false;
                            };
                            if pid == my_pid {
                                return false;
                            }
                            let is_fs = is_window_fullscreen(hwnd);
                            if !hide_on_desktop && !is_fs {
                                return false;
                            }
                            let info = inspect_process(pid);
                            if is_excluded_process(&info.exe_name)
                                || is_non_3d_fullscreen_app(&info.exe_name)
                            {
                                return false;
                            }
                            // Only start the ETW session once a real 3D/fullscreen candidate is present.
                            if !is_fs && info.detected_api.is_empty() {
                                return false;
                            }
                            let tr_opt = tracer_c.lock().ok().and_then(|mut t| t.ensure_started());
                            let _ = seen_pid_c.swap(pid, Ordering::Relaxed);
                            if let Some(tr) = &tr_opt {
                                tr.set_target_pid(pid);
                            }
                            let etw_active = tr_opt.as_ref().is_some_and(|tr| {
                                let snap = tr.snapshot();
                                snap.displayed_fps >= 1.0 || (is_fs && !snap.api_hint.is_empty())
                            });
                            let should_show = if hide_on_desktop {
                                etw_active || (is_fs && !info.detected_api.is_empty())
                            } else {
                                !info.detected_api.is_empty() || etw_active
                            };
                            if should_show {
                                if let Ok(mut prev_fg) = fg_c.lock() {
                                    *prev_fg = info;
                                }
                                if is_fs {
                                    handle_c.set_target_monitor(monitor_rect_for_window(hwnd));
                                } else {
                                    handle_c.set_target_monitor(None);
                                }
                                handle_c.set_auto_visible(true);
                                return true;
                            }
                            false
                        })
                        .await;

                    if !triggered {
                        continue;
                    }
                }
                ticks = ticks.wrapping_add(1);
                let periodic_reassert = ticks % 8 == 0; // every ~2 seconds

                let gpu_c = gpu.clone();
                let tracer_c = tracer_bg.clone();
                let cpu_c = cpu_mon.clone();
                let fg_c = last_fg.clone();
                let seen_pid_c = last_seen_pid.clone();
                let last_fs_c = last_fg_fullscreen.clone();
                let handle_c = handle_bg.clone();
                let pub_c = publisher.clone();

                let (next, fg_hwnd_raw, force_z, allow_retop) = cx
                    .background_executor()
                    .spawn(async move {
                        let (tr_opt, etw_err) = match tracer_c.lock() {
                            Ok(mut t) => (t.ensure_started(), t.error()),
                            Err(_) => (None, None),
                        };
                        let mut d = OverlayData {
                            etw_status: etw_err,
                            ..Default::default()
                        };

                        if let Ok(g) = gpu_c.lock() {
                            if let Ok(live) = g.poll_live() {
                                d.temp_c = live.telemetry.temp_c;
                                d.gpu_util_pct = live.telemetry.gpu_util_pct;
                                d.core_mhz = live.telemetry.core_clock_mhz;
                                d.mem_mhz = live.telemetry.mem_clock_mhz;
                                d.vram_used_mb = live.telemetry.vram_used_mb;
                                d.vram_total_mb = live.telemetry.vram_total_mb;
                                d.power_w = live.telemetry.power_draw_w;
                                d.power_limit_w = live.telemetry.power_limit.current_w;
                                d.power_limit_max_w = live.telemetry.power_limit.max_w;
                                d.perf_cap_reasons = live.telemetry.perf_cap_reasons;
                                if let Some(f) = live.fans.first() {
                                    d.fan_pct = f.speed_pct;
                                    d.fan_rpm = f.rpm;
                                }
                            }
                        }

                        if let Ok(mut cpu) = cpu_c.lock() {
                            d.cpu_pct = cpu.sample_pct();
                        }

                        let mut fg_changed = false;
                        let mut fs_changed = false;
                        let mut fg_hwnd_raw: isize = 0;
                        if let Some((pid, fg_hwnd)) = query_foreground_window() {
                            if pid != my_pid {
                                fg_hwnd_raw = fg_hwnd.0 as isize;
                                let is_fs = is_window_fullscreen(fg_hwnd);
                                let prev_fs = last_fs_c.swap(is_fs, Ordering::Relaxed);
                                fs_changed = prev_fs != is_fs;

                                if is_fs {
                                    handle_c.set_target_monitor(monitor_rect_for_window(fg_hwnd));
                                } else {
                                    handle_c.set_target_monitor(None);
                                }

                                let prev_seen = seen_pid_c.swap(pid, Ordering::Relaxed);
                                if prev_seen != pid {
                                    fg_changed = true;
                                    let info = inspect_process(pid);
                                    if !is_excluded_process(&info.exe_name) {
                                        if let Ok(mut prev) = fg_c.lock() {
                                            *prev = info;
                                        }
                                        if let Some(tr) = &tr_opt {
                                            tr.set_target_pid(pid);
                                        }
                                    }
                                }
                            }
                        }

                        if let Ok(prev) = fg_c.lock() {
                            d.fg = prev.clone();
                        }
                        if let Some(tr) = &tr_opt {
                            d.frames = tr.snapshot();
                        }
                        if let Some(p) = pub_c.as_ref() {
                            p.publish(d.frames.displayed_fps, d.frames.real_fps, &d.fg.exe_name);
                        }

                        (
                            d,
                            fg_hwnd_raw,
                            periodic_reassert || fg_changed || fs_changed,
                            periodic_reassert || fg_changed || fs_changed,
                        )
                    })
                    .await;

                let has_active_etw = !next.fg.exe_name.is_empty()
                    && !is_excluded_process(&next.fg.exe_name)
                    && !is_non_3d_fullscreen_app(&next.fg.exe_name)
                    && next.frames.displayed_fps >= 1.0;
                if has_active_etw {
                    no_etw_ticks = 0;
                    handle_bg.clear_manual_show();
                } else if handle_bg.settings().hide_on_desktop && !handle_bg.is_manual_show() {
                    no_etw_ticks = no_etw_ticks.saturating_add(1);
                    if no_etw_ticks >= AUTO_HIDE_GRACE_TICKS {
                        no_etw_ticks = 0;
                        if let Ok(mut prev) = last_fg.lock() {
                            *prev = ForegroundProcess::default();
                        }
                        last_seen_pid.store(0, Ordering::Relaxed);
                        handle_bg.set_auto_visible(false);
                        continue;
                    }
                } else {
                    no_etw_ticks = 0;
                }

                let updated = this.update(cx, |view, cx| {
                    view.data = next;
                    view.settings = view.handle.settings();
                    let fg_hwnd = if fg_hwnd_raw != 0 {
                        Some(HWND(fg_hwnd_raw as *mut _))
                    } else {
                        None
                    };
                    view.handle
                        .reassert_topmost_for(fg_hwnd, force_z, allow_retop);
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            data: OverlayData {
                etw_status: initial_etw_err,
                ..Default::default()
            },
            handle,
            settings: initial_settings,
            _tracer: tracer,
            _singleton: singleton,
        }
    }
}

fn perf_cap_hud_colors(severity: PerfCapSeverity) -> (u32, u32) {
    match severity {
        PerfCapSeverity::Danger => (HUD_DANGER, 0xef444433),
        PerfCapSeverity::Warn => (HUD_WARN, 0xf59e0b33),
        PerfCapSeverity::Info => (HUD_CYAN, 0x38bdf833),
        PerfCapSeverity::Good => (HUD_ACCENT, 0x76b90033),
        PerfCapSeverity::Neutral => (HUD_MUTED, 0x9aa4b826),
    }
}

impl Render for OverlayView {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.handle.set_scale_factor(window.scale_factor());
        let d = &self.data;
        let perf_cap = interpret_perf_cap(
            d.perf_cap_reasons,
            d.gpu_util_pct,
            d.core_mhz,
            0,
            d.power_w,
            d.power_limit_w,
            d.power_limit_max_w,
        );
        let (pc_fg, pc_bg) = perf_cap_hud_colors(perf_cap.severity);

        let api_label = if !d.fg.detected_api.is_empty() {
            d.fg.detected_api
        } else if !d.frames.api_hint.is_empty() {
            d.frames.api_hint
        } else {
            "IDLE"
        };

        let exe_label = if d.fg.exe_name.is_empty() {
            String::new()
        } else if d.fg.exe_name.len() > 20 {
            format!("{}…", &d.fg.exe_name[..19])
        } else {
            d.fg.exe_name.clone()
        };

        let fps_str = if d.frames.displayed_fps >= 1.0 {
            format!("{:.0}", d.frames.displayed_fps)
        } else {
            "--".to_string()
        };
        let fg_badge = if d.frames.framegen_active && d.frames.real_fps >= 1.0 {
            let mult = d.frames.displayed_fps / d.frames.real_fps;
            Some(format!("FG {mult:.1}×"))
        } else {
            None
        };
        let real_fps_str = if d.frames.framegen_active && d.frames.real_fps >= 1.0 {
            Some(format!("Real {:.0}", d.frames.real_fps))
        } else {
            None
        };
        let ms_str = if d.frames.avg_ms > 0.01 {
            format!("{:.1} ms", d.frames.avg_ms)
        } else {
            "-- ms".to_string()
        };
        let low1_val = if d.frames.low_1pct_fps >= 1.0 {
            format!("{:.0}", d.frames.low_1pct_fps)
        } else {
            "--".to_string()
        };

        let vram_gb_used = d.vram_used_mb as f32 / 1024.0;
        let vram_gb_tot = d.vram_total_mb as f32 / 1024.0;
        let s = self.settings.scale_factor();
        let spx = |v: f32| px(v * s);

        if self.settings.position.is_bar() {
            let sep = || div().w(px(1.0)).h(spx(18.0)).bg(rgba(0xffffff22));
            return div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .size_full()
                .px(spx(14.0))
                .gap(spx(12.0))
                .rounded(spx(10.0))
                .bg(rgba(0x0b0e14d8))
                .border_1()
                .border_color(rgba(0x272e3dcc))
                .text_color(rgb(HUD_TEXT))
                .text_size(spx(13.5))
                .overflow_hidden()
                // FPS + optional FG + 1% low + frametime
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(spx(10.0))
                        .flex_shrink_0()
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(spx(5.0))
                                .child(
                                    div()
                                        .text_size(spx(22.0))
                                        .line_height(spx(24.0))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(rgb(HUD_ACCENT))
                                        .child(fps_str),
                                )
                                .child(
                                    div()
                                        .text_size(spx(13.0))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(rgb(HUD_MUTED))
                                        .child(if fg_badge.is_some() { "OUT" } else { "FPS" }),
                                ),
                        )
                        .when_some(fg_badge, |el, badge| {
                            el.child(
                                div()
                                    .px(spx(6.0))
                                    .py(spx(1.0))
                                    .rounded(spx(4.0))
                                    .bg(rgba(0x38bdf833))
                                    .text_size(spx(12.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(HUD_CYAN))
                                    .child(badge),
                            )
                        })
                        .when_some(real_fps_str, |el, r| {
                            el.child(
                                div()
                                    .text_size(spx(13.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(HUD_TEXT))
                                    .child(r),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(spx(4.0))
                                .child(
                                    div()
                                        .text_size(spx(12.5))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(rgb(HUD_MUTED))
                                        .child("1%"),
                                )
                                .child(
                                    div()
                                        .text_size(spx(16.0))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(rgb(HUD_WARN))
                                        .child(low1_val),
                                ),
                        )
                        .child(
                            div()
                                .text_size(spx(13.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(rgb(HUD_CYAN))
                                .child(ms_str),
                        ),
                )
                .child(sep())
                // GPU + PerfCap
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(spx(8.0))
                        .flex_shrink_0()
                        .child(
                            div()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(rgb(HUD_MUTED))
                                .child("GPU"),
                        )
                        .child(
                            div()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(rgb(HUD_TEXT))
                                .child(format!("{}%", d.gpu_util_pct)),
                        )
                        .child(
                            div()
                                .text_color(rgb(HUD_MUTED))
                                .child(format!("{}°C · {} MHz", d.temp_c, d.core_mhz)),
                        )
                        .child(
                            div()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(rgb(HUD_CYAN))
                                .child(format!("{:.0}W", d.power_w)),
                        )
                        .child(
                            div()
                                .px(spx(5.0))
                                .py(spx(1.0))
                                .rounded(spx(3.0))
                                .bg(rgba(pc_bg))
                                .text_size(spx(10.5))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(rgb(pc_fg))
                                .child(perf_cap.short_label),
                        ),
                )
                .child(sep())
                // VRAM + Fan + CPU + API
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(spx(10.0))
                        .flex_shrink_0()
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(spx(5.0))
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(rgb(HUD_MUTED))
                                        .child("MEM"),
                                )
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(format!("{:.1}/{:.0}G", vram_gb_used, vram_gb_tot)),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(spx(5.0))
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(rgb(HUD_MUTED))
                                        .child("FAN"),
                                )
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(format!("{}%", d.fan_pct)),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(spx(5.0))
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(rgb(HUD_MUTED))
                                        .child("CPU"),
                                )
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(format!("{:.0}%", d.cpu_pct)),
                                ),
                        )
                        .child(
                            div()
                                .px(spx(5.0))
                                .py(spx(1.0))
                                .rounded(spx(3.0))
                                .bg(rgba(0xffffff14))
                                .text_size(spx(11.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(rgb(HUD_MUTED))
                                .child(if d.etw_status.is_some() {
                                    "Admin?"
                                } else {
                                    api_label
                                }),
                        ),
                );
        }

        let frametimes = d.frames.frametimes_ms.clone();

        // Live frametime graph canvas
        let ft_graph = canvas(
            |bounds, _, _| bounds,
            move |bounds, _, window, _| {
                let ox: f32 = bounds.origin.x.into();
                let oy: f32 = bounds.origin.y.into();
                let w: f32 = bounds.size.width.into();
                let h: f32 = bounds.size.height.into();
                if w <= 1.0 || h <= 1.0 {
                    return;
                }

                // Dynamic max scale: at least 33.3ms (30fps), expands if spikes exceed it
                let max_ft = frametimes
                    .iter()
                    .copied()
                    .fold(33.3f32, f32::max)
                    .min(100.0);

                // Reference lines at 8.3ms (120fps) and 16.7ms (60fps)
                for ref_ms in [8.33f32, 16.67f32] {
                    if ref_ms < max_ft {
                        let y = oy + (1.0 - (ref_ms / max_ft)) * h;
                        let mut p = PathBuilder::stroke(px(1.0));
                        p.move_to(point(px(ox), px(y)));
                        p.line_to(point(px(ox + w), px(y)));
                        if let Ok(path) = p.build() {
                            window.paint_path(path, rgba(0xffffff1c));
                        }
                    }
                }

                if frametimes.len() >= 2 {
                    let n = frametimes.len();
                    let dx = w / (n.max(2) - 1) as f32;
                    let mut pb = PathBuilder::stroke(px(1.8));
                    for (i, &ft) in frametimes.iter().enumerate() {
                        let x = ox + i as f32 * dx;
                        let y = oy + (1.0 - (ft / max_ft).clamp(0.0, 1.0)) * h;
                        if i == 0 {
                            pb.move_to(point(px(x), px(y)));
                        } else {
                            pb.line_to(point(px(x), px(y)));
                        }
                    }
                    if let Ok(path) = pb.build() {
                        window.paint_path(path, rgb(HUD_ACCENT));
                    }
                }
            },
        )
        .w(spx(GRAPH_W))
        .h(spx(GRAPH_H));

        let row_font = spx(13.5);
        let label_w = spx(40.0);

        div()
            .flex()
            .flex_col()
            .size_full()
            .gap(spx(6.0))
            .p(spx(12.0))
            .rounded(spx(10.0))
            .bg(rgba(0x0b0e14d8))
            .border_1()
            .border_color(rgba(0x272e3dcc))
            .text_color(rgb(HUD_TEXT))
            // 1. Hero row: FPS + optional FG/Real + 1% low
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(spx(6.0))
                            .child(
                                div()
                                    .text_size(spx(26.0))
                                    .line_height(spx(28.0))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(rgb(HUD_ACCENT))
                                    .child(fps_str),
                            )
                            .child(
                                div()
                                    .text_size(spx(13.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(HUD_MUTED))
                                    .child(if fg_badge.is_some() { "OUT" } else { "FPS" }),
                            )
                            .when_some(fg_badge, |el, badge| {
                                el.child(
                                    div()
                                        .px(spx(6.0))
                                        .py(spx(1.0))
                                        .rounded(spx(4.0))
                                        .bg(rgba(0x38bdf833))
                                        .text_size(spx(12.0))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(rgb(HUD_CYAN))
                                        .child(badge),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(spx(10.0))
                            .when_some(real_fps_str, |el, r| {
                                el.child(
                                    div()
                                        .text_size(spx(13.5))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(rgb(HUD_TEXT))
                                        .child(r),
                                )
                            })
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(spx(4.0))
                                    .child(
                                        div()
                                            .text_size(spx(12.5))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(HUD_MUTED))
                                            .child("1%"),
                                    )
                                    .child(
                                        div()
                                            .text_size(spx(16.0))
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(rgb(HUD_WARN))
                                            .child(low1_val),
                                    ),
                            ),
                    ),
            )
            // 2. Frametime graph with ms (top-right) and API badge (top-left) inside
            .child(
                div()
                    .relative()
                    .w(spx(GRAPH_W))
                    .h(spx(GRAPH_H))
                    .rounded(spx(5.0))
                    .bg(rgba(0x05070ad8))
                    .border_1()
                    .border_color(rgba(0x272e3d99))
                    .overflow_hidden()
                    .child(ft_graph)
                    .child(
                        div()
                            .absolute()
                            .top(spx(4.0))
                            .left(spx(6.0))
                            .px(spx(5.0))
                            .py(spx(1.0))
                            .rounded(spx(3.0))
                            .bg(rgba(0x0b0e14cc))
                            .text_size(spx(11.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(HUD_MUTED))
                            .child(if d.etw_status.is_some() {
                                "ETW needs Admin"
                            } else {
                                api_label
                            }),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(spx(3.0))
                            .right(spx(6.0))
                            .px(spx(5.0))
                            .py(spx(1.0))
                            .rounded(spx(3.0))
                            .bg(rgba(0x0b0e14cc))
                            .text_size(spx(13.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(HUD_CYAN))
                            .child(ms_str),
                    ),
            )
            // Subtle divider between frame metrics and hardware telemetry
            .child(div().w_full().h(px(1.0)).bg(rgba(0xffffff1a)))
            // 3. Hardware telemetry: GPU load + wattage, Fan, GPU memory, CPU load (last)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(spx(4.0))
                    .text_size(row_font)
                    // GPU load, temp, clock + wattage
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(spx(6.0))
                                    .child(
                                        div()
                                            .w(label_w)
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(HUD_MUTED))
                                            .child("GPU"),
                                    )
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(rgb(HUD_TEXT))
                                            .child(format!("{}%", d.gpu_util_pct)),
                                    )
                                    .child(
                                        div()
                                            .text_color(rgb(HUD_MUTED))
                                            .child(format!("{}°C · {} MHz", d.temp_c, d.core_mhz)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(spx(5.0))
                                    .child(
                                        div()
                                            .px(spx(5.0))
                                            .py(spx(1.0))
                                            .rounded(spx(3.0))
                                            .bg(rgba(pc_bg))
                                            .text_size(spx(10.5))
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(rgb(pc_fg))
                                            .child(perf_cap.short_label),
                                    )
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(HUD_CYAN))
                                            .child(format!("{:.0} W", d.power_w)),
                                    ),
                            ),
                    )
                    // Fan speed + RPM
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(spx(6.0))
                                    .child(
                                        div()
                                            .w(label_w)
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(HUD_MUTED))
                                            .child("FAN"),
                                    )
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(HUD_TEXT))
                                            .child(format!("{}%", d.fan_pct)),
                                    ),
                            )
                            .child(
                                div()
                                    .text_color(rgb(HUD_MUTED))
                                    .child(format!("{} RPM", d.fan_rpm)),
                            ),
                    )
                    // GPU memory (VRAM) + clock
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(spx(6.0))
                                    .child(
                                        div()
                                            .w(label_w)
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(HUD_MUTED))
                                            .child("MEM"),
                                    )
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(HUD_TEXT))
                                            .child(format!("{:.1} / {:.0} GB", vram_gb_used, vram_gb_tot)),
                                    ),
                            )
                            .child(
                                div()
                                    .text_color(rgb(HUD_MUTED))
                                    .child(format!("{} MHz", d.mem_mhz)),
                            ),
                    )
                    // CPU load (last) + active exe name on right
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(spx(6.0))
                                    .child(
                                        div()
                                            .w(label_w)
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(HUD_MUTED))
                                            .child("CPU"),
                                    )
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(HUD_TEXT))
                                            .child(format!("{:.0}%", d.cpu_pct)),
                                    ),
                            )
                            .when(!exe_label.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(spx(12.5))
                                        .text_color(rgb(HUD_MUTED))
                                        .child(exe_label),
                                )
                            }),
                    ),
            )
    }
}

/// Opens the overlay window if no other `nvctl` process already owns the overlay singleton.
/// Returns `true` if opened, or `false` if another overlay instance is already running.
pub fn open_overlay_window(
    gpu: Arc<Mutex<GpuController>>,
    handle: OverlayHandle,
    wait_for_3d: bool,
    cx: &mut App,
) -> bool {
    let Some(singleton) = OverlaySingletonGuard::try_acquire() else {
        return false;
    };
    let initial_settings = handle.settings();
    let start_hidden = wait_for_3d || initial_settings.hide_on_desktop;
    handle.visible.store(!start_hidden, Ordering::SeqCst);
    handle.waiting_for_3d.store(wait_for_3d, Ordering::SeqCst);
    handle.user_hidden.store(false, Ordering::SeqCst);
    handle.manual_show.store(false, Ordering::SeqCst);
    let s = initial_settings.scale_factor();
    let (init_w, init_h) = if initial_settings.position.is_bar() {
        (BAR_W * s, BAR_H * s)
    } else {
        (OVERLAY_W * s, OVERLAY_H * s)
    };
    let bounds = Bounds::new(
        point(px(OVERLAY_MARGIN), px(OVERLAY_MARGIN)),
        size(px(init_w), px(init_h)),
    );
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: None,
            focus: false,
            show: !start_hidden,
            kind: WindowKind::PopUp,
            is_movable: false,
            is_resizable: false,
            window_background: WindowBackgroundAppearance::Transparent,
            ..Default::default()
        },
        move |window, cx| {
            cx.new(|cx| OverlayView::new(gpu, handle, singleton, wait_for_3d, window, cx))
        },
    )
    .detach();
    true
}

/// Spawns the standalone `nvctl overlay` process if one is not already running.
/// When `wait_for_3d` is true, the overlay starts hidden on the desktop and automatically
/// shows itself when the first fullscreen 3D application starts.
/// Returns `Ok(true)` if a new overlay process was spawned, or `Ok(false)` if one is already running.
pub fn spawn_overlay_if_not_running(gpu_index: Option<u32>, wait_for_3d: bool) -> Result<bool> {
    if OverlaySingletonGuard::is_running() {
        return Ok(false);
    }
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    if let Some(idx) = gpu_index {
        if idx != 0 {
            cmd.arg("--gpu").arg(idx.to_string());
        }
    }
    cmd.arg("overlay");
    if wait_for_3d {
        cmd.arg("--wait-for-3d");
    }
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()?;
    Ok(true)
}

pub fn run_standalone_overlay(gpu_index: u32, wait_for_3d: bool) -> Result<()> {
    // Fail fast before initializing GPUI if another overlay is already active
    let Some(singleton) = OverlaySingletonGuard::try_acquire() else {
        eprintln!("nvctl overlay is already running (press Ctrl+Shift+O to toggle it).");
        return Ok(());
    };
    drop(singleton);

    let gpu = Arc::new(Mutex::new(GpuController::open(gpu_index)?));
    let handle = OverlayHandle::new();

    gpui_platform::application().run(move |cx: &mut App| {
        let _ = open_overlay_window(gpu.clone(), handle.clone(), wait_for_3d, cx);
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon_1440p() -> RECT {
        RECT {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1440,
        }
    }

    #[test]
    fn card_positions_in_all_four_corners() {
        let mon = mon_1440p();
        let tl = compute_physical_bounds(
            OverlaySettings {
                position: OverlayPosition::TopLeft,
                scale_pct: 100,
                ..Default::default()
            },
            1.0,
            mon,
        );
        let tr = compute_physical_bounds(
            OverlaySettings {
                position: OverlayPosition::TopRight,
                scale_pct: 100,
                ..Default::default()
            },
            1.0,
            mon,
        );
        let bl = compute_physical_bounds(
            OverlaySettings {
                position: OverlayPosition::BottomLeft,
                scale_pct: 100,
                ..Default::default()
            },
            1.0,
            mon,
        );
        let br = compute_physical_bounds(
            OverlaySettings {
                position: OverlayPosition::BottomRight,
                scale_pct: 100,
                ..Default::default()
            },
            1.0,
            mon,
        );

        assert_eq!(tl, (16, 16, 344, 228));
        assert_eq!(tr, (2560 - 344 - 16, 16, 344, 228));
        assert_eq!(bl, (16, 1440 - 228 - 16, 344, 228));
        assert_eq!(br, (2560 - 344 - 16, 1440 - 228 - 16, 344, 228));
    }

    #[test]
    fn top_and_bottom_bar_modes_and_scaling() {
        let mon = mon_1440p();
        let top = compute_physical_bounds(
            OverlaySettings {
                position: OverlayPosition::TopBar,
                scale_pct: 100,
                ..Default::default()
            },
            1.0,
            mon,
        );
        assert_eq!(top, ((2560 - 1060) / 2, 8, 1060, 44));

        let bottom_150 = compute_physical_bounds(
            OverlaySettings {
                position: OverlayPosition::BottomBar,
                scale_pct: 150,
                ..Default::default()
            },
            1.0,
            mon,
        );
        assert_eq!(bottom_150.2, 1590);
        assert_eq!(bottom_150.3, 66);
        assert_eq!(bottom_150.0, (2560 - 1590) / 2);
        assert_eq!(bottom_150.1, 1440 - 66 - 8);
    }

    #[test]
    fn secondary_monitor_bounds_follow_fullscreen_display() {
        let sec = RECT {
            left: 2560,
            top: 0,
            right: 4480,
            bottom: 1080,
        };
        let tr = compute_physical_bounds(
            OverlaySettings {
                position: OverlayPosition::TopRight,
                scale_pct: 100,
                ..Default::default()
            },
            1.0,
            sec,
        );
        assert_eq!(tr, (4480 - 344 - 16, 16, 344, 228));
    }
}
