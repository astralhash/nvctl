use libloading::Library;
use std::ffi::c_void;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetClientRect, GetDesktopWindow, GetForegroundWindow, GetShellWindow,
    GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible, WS_CAPTION,
};

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FileTime {
    low: u32,
    high: u32,
}

impl FileTime {
    fn as_u64(self) -> u64 {
        ((self.high as u64) << 32) | (self.low as u64)
    }
}

pub struct CpuMonitor {
    prev_idle: u64,
    prev_kernel: u64,
    prev_user: u64,
}

impl CpuMonitor {
    pub fn new() -> Self {
        let (idle, kernel, user) = read_system_times().unwrap_or((0, 0, 0));
        Self {
            prev_idle: idle,
            prev_kernel: kernel,
            prev_user: user,
        }
    }

    pub fn sample_pct(&mut self) -> f32 {
        let Some((idle, kernel, user)) = read_system_times() else {
            return 0.0;
        };
        let d_idle = idle.saturating_sub(self.prev_idle);
        let d_kernel = kernel.saturating_sub(self.prev_kernel);
        let d_user = user.saturating_sub(self.prev_user);
        self.prev_idle = idle;
        self.prev_kernel = kernel;
        self.prev_user = user;

        let total = d_kernel.saturating_add(d_user);
        if total == 0 {
            return 0.0;
        }
        let busy = total.saturating_sub(d_idle);
        ((busy as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32
    }
}

fn read_system_times() -> Option<(u64, u64, u64)> {
    unsafe {
        let k32 = Library::new("kernel32.dll").ok()?;
        let get_times = k32
            .get::<unsafe extern "system" fn(*mut FileTime, *mut FileTime, *mut FileTime) -> i32>(
                b"GetSystemTimes\0",
            )
            .ok()?;
        let (mut idle, mut kernel, mut user) =
            (FileTime::default(), FileTime::default(), FileTime::default());
        if get_times(&mut idle, &mut kernel, &mut user) == 0 {
            return None;
        }
        Some((idle.as_u64(), kernel.as_u64(), user.as_u64()))
    }
}

#[derive(Debug, Clone, Default)]
pub struct ForegroundProcess {
    #[allow(dead_code)]
    pub pid: u32,
    pub exe_name: String,
    pub detected_api: &'static str,
}

/// Returns true for Windows shell / Microsoft system & utility processes that should not
/// steal focus from the last tracked game in the performance overlay.
pub fn is_excluded_process(exe_name: &str) -> bool {
    let lower = exe_name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "explorer.exe"
            | "windowsterminal.exe"
            | "cmd.exe"
            | "powershell.exe"
            | "pwsh.exe"
            | "conhost.exe"
            | "openconsole.exe"
            | "shellexperiencehost.exe"
            | "startmenuexperiencehost.exe"
            | "searchhost.exe"
            | "searchapp.exe"
            | "searchui.exe"
            | "applicationframehost.exe"
            | "lockapp.exe"
            | "textinputhost.exe"
            | "systemsettings.exe"
            | "taskmgr.exe"
            | "dwm.exe"
            | "csrss.exe"
            | "ctfmon.exe"
            | "sihost.exe"
            | "pickerhost.exe"
            | "snippingtool.exe"
            | "screenclippinghost.exe"
            | "notepad.exe"
            | "mspaint.exe"
            | "mmc.exe"
            | "regedit.exe"
            | "msiexec.exe"
            | "consent.exe"
            | "nvctl.exe"
    )
}

/// Returns true for non-3D desktop apps (browsers, media players, editors, remote desktop)
/// that may load D3D11/OpenGL for hardware-accelerated UI/video and go fullscreen without
/// being a 3D game or 3D application.
pub fn is_non_3d_fullscreen_app(exe_name: &str) -> bool {
    let lower = exe_name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "chrome.exe"
            | "msedge.exe"
            | "firefox.exe"
            | "brave.exe"
            | "opera.exe"
            | "vivaldi.exe"
            | "waterfox.exe"
            | "zen.exe"
            | "librewolf.exe"
            | "arc.exe"
            | "iexplore.exe"
            | "vlc.exe"
            | "mpv.exe"
            | "mpc-hc.exe"
            | "mpc-hc64.exe"
            | "mpc-be.exe"
            | "mpc-be64.exe"
            | "potplayermini.exe"
            | "potplayermini64.exe"
            | "wmplayer.exe"
            | "video.ui.exe"
            | "microsoft.media.player.exe"
            | "code.exe"
            | "devenv.exe"
            | "discord.exe"
            | "spotify.exe"
            | "slack.exe"
            | "teams.exe"
            | "ms-teams.exe"
            | "zoom.exe"
            | "obs64.exe"
            | "obs32.exe"
            | "mstsc.exe"
            | "msrdc.exe"
            | "powerpnt.exe"
            | "winword.exe"
            | "excel.exe"
            | "acrobat.exe"
            | "acrord32.exe"
            | "photos.exe"
            | "microsoft.photos.exe"
            | "photosapp.exe"
    )
}

pub fn query_foreground_window() -> Option<(u32, HWND)> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 { None } else { Some((pid, hwnd)) }
    }
}

pub fn query_foreground_pid() -> Option<u32> {
    query_foreground_window().map(|(pid, _)| pid)
}

fn is_rect_fullscreen(
    win_rect: RECT,
    mon_rect: RECT,
    has_caption: bool,
    client_size: Option<(i32, i32)>,
) -> bool {
    let covers_monitor = win_rect.left <= mon_rect.left
        && win_rect.top <= mon_rect.top
        && win_rect.right >= mon_rect.right
        && win_rect.bottom >= mon_rect.bottom;
    if !covers_monitor {
        return false;
    }

    // Distinguish true fullscreen (borderless or exclusive) from a normal maximized
    // window on a monitor with an auto-hidden taskbar.
    if !has_caption {
        return true;
    }

    if let Some((client_w, client_h)) = client_size {
        let mon_w = mon_rect.right - mon_rect.left;
        let mon_h = mon_rect.bottom - mon_rect.top;
        return client_w >= mon_w - 4 && client_h >= mon_h - 4;
    }
    false
}

/// Returns true if `hwnd` is a visible, non-minimized fullscreen window (exclusive or borderless)
/// covering its entire monitor.
pub fn is_window_fullscreen(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        if hwnd == GetDesktopWindow() || hwnd == GetShellWindow() {
            return false;
        }
        let mut win_rect = RECT::default();
        if GetWindowRect(hwnd, &mut win_rect).is_err() {
            return false;
        }
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if hmon.0.is_null() {
            return false;
        }
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return false;
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let has_caption = (style & WS_CAPTION.0) == WS_CAPTION.0;
        let client_size = if has_caption {
            let mut cr = RECT::default();
            if GetClientRect(hwnd, &mut cr).is_ok() {
                Some((cr.right - cr.left, cr.bottom - cr.top))
            } else {
                None
            }
        } else {
            None
        };
        is_rect_fullscreen(win_rect, mi.rcMonitor, has_caption, client_size)
    }
}

pub fn inspect_process(pid: u32) -> ForegroundProcess {
    const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
    const PROCESS_VM_READ: u32 = 0x0010;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const LIST_MODULES_ALL: u32 = 0x03;

    unsafe {
        let Ok(k32) = Library::new("kernel32.dll") else {
            return ForegroundProcess {
                pid,
                exe_name: format!("PID {pid}"),
                detected_api: "",
            };
        };

        let Ok(open_proc) =
            k32.get::<unsafe extern "system" fn(u32, i32, u32) -> *mut c_void>(b"OpenProcess\0")
        else {
            return ForegroundProcess {
                pid,
                exe_name: format!("PID {pid}"),
                detected_api: "",
            };
        };
        let Ok(close_handle) =
            k32.get::<unsafe extern "system" fn(*mut c_void) -> i32>(b"CloseHandle\0")
        else {
            return ForegroundProcess {
                pid,
                exe_name: format!("PID {pid}"),
                detected_api: "",
            };
        };
        let Ok(query_name) = k32
            .get::<unsafe extern "system" fn(*mut c_void, u32, *mut u16, *mut u32) -> i32>(
                b"QueryFullProcessImageNameW\0",
            )
        else {
            return ForegroundProcess {
                pid,
                exe_name: format!("PID {pid}"),
                detected_api: "",
            };
        };

        // Try full query+vm_read first so we can inspect loaded graphics DLLs; fallback to limited.
        let mut can_enum_mods = true;
        let mut handle = open_proc(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid);
        if handle.is_null() {
            can_enum_mods = false;
            handle = open_proc(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        }
        if handle.is_null() {
            return ForegroundProcess {
                pid,
                exe_name: format!("PID {pid}"),
                detected_api: "",
            };
        }

        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let exe_name = if query_name(handle, 0, buf.as_mut_ptr(), &mut len) != 0 && len > 0 {
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            full.rsplit(['\\', '/']).next().unwrap_or(&full).to_string()
        } else {
            format!("PID {pid}")
        };

        let mut detected_api = "";
        if can_enum_mods {
            if let Ok(psapi) = Library::new("psapi.dll") {
                if let (Ok(enum_mods), Ok(get_mod_base)) = (
                    psapi.get::<unsafe extern "system" fn(
                        *mut c_void,
                        *mut *mut c_void,
                        u32,
                        *mut u32,
                        u32,
                    ) -> i32>(b"EnumProcessModulesEx\0"),
                    psapi.get::<unsafe extern "system" fn(
                        *mut c_void,
                        *mut c_void,
                        *mut u16,
                        u32,
                    ) -> u32>(b"GetModuleBaseNameW\0"),
                ) {
                    let mut mods = [std::ptr::null_mut(); 512];
                    let mut needed: u32 = 0;
                    if enum_mods(
                        handle,
                        mods.as_mut_ptr(),
                        (mods.len() * std::mem::size_of::<*mut c_void>()) as u32,
                        &mut needed,
                        LIST_MODULES_ALL,
                    ) != 0
                    {
                        let count = (needed as usize / std::mem::size_of::<*mut c_void>())
                            .min(mods.len());
                        let (mut dx12, mut dx11, mut dx9, mut vk, mut gl) =
                            (false, false, false, false, false);
                        let mut name_buf = [0u16; 128];
                        for m in &mods[..count] {
                            let n = get_mod_base(
                                handle,
                                *m,
                                name_buf.as_mut_ptr(),
                                name_buf.len() as u32,
                            );
                            if n > 0 {
                                let mod_name = String::from_utf16_lossy(&name_buf[..n as usize])
                                    .to_ascii_lowercase();
                                match mod_name.as_str() {
                                    "d3d12.dll" | "d3d12core.dll" => dx12 = true,
                                    "d3d11.dll" => dx11 = true,
                                    "d3d9.dll" => dx9 = true,
                                    "vulkan-1.dll" => vk = true,
                                    "opengl32.dll" => gl = true,
                                    _ => {}
                                }
                            }
                        }
                        detected_api = if dx12 {
                            "DX12"
                        } else if vk {
                            "Vulkan"
                        } else if dx11 {
                            "DX11"
                        } else if dx9 {
                            "DX9"
                        } else if gl {
                            "OpenGL"
                        } else {
                            ""
                        };
                    }
                }
            }
        }

        close_handle(handle);
        ForegroundProcess {
            pid,
            exe_name,
            detected_api,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn borderless_and_exclusive_fullscreen_are_detected() {
        let mon = rect(0, 0, 2560, 1440);
        // Borderless fullscreen (no WS_CAPTION)
        assert!(is_rect_fullscreen(mon, mon, false, None));
        // Exclusive fullscreen with WS_CAPTION bit still set, client covers monitor
        assert!(is_rect_fullscreen(mon, mon, true, Some((2560, 1440))));
        // Borderless fullscreen on secondary monitor to the left
        let sec = rect(-1920, 0, 0, 1080);
        assert!(is_rect_fullscreen(sec, sec, false, None));
    }

    #[test]
    fn windowed_and_maximized_desktop_windows_are_not_fullscreen() {
        let mon = rect(0, 0, 2560, 1440);
        // Regular windowed app
        assert!(!is_rect_fullscreen(
            rect(100, 100, 2020, 1180),
            mon,
            true,
            Some((1920, 1080))
        ));
        // Maximized window with visible taskbar (48px)
        assert!(!is_rect_fullscreen(
            rect(-8, -8, 2568, 1400),
            mon,
            true,
            Some((2560, 1360))
        ));
        // Maximized window with auto-hidden taskbar (titlebar shrinks client height)
        assert!(!is_rect_fullscreen(
            rect(-8, -8, 2568, 1448),
            mon,
            true,
            Some((2560, 1408))
        ));
    }

    #[test]
    fn non_3d_fullscreen_apps_are_filtered() {
        assert!(is_non_3d_fullscreen_app("chrome.exe"));
        assert!(is_non_3d_fullscreen_app("MSEDGE.EXE"));
        assert!(is_non_3d_fullscreen_app("vlc.exe"));
        assert!(!is_non_3d_fullscreen_app("Cyberpunk2077.exe"));
        assert!(!is_non_3d_fullscreen_app("FurMark_GUI.exe"));
    }
}
