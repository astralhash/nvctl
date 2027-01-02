use crate::icon;
use crate::overlay::OverlayHandle;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::OnceLock;
use std::thread;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, MF_SEPARATOR,
    MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW, SMTO_ABORTIFHUNG,
    SendMessageTimeoutW, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TrackPopupMenu,
    TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_COMMAND, WM_DESTROY, WM_HOTKEY,
    WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSW,
};
use windows::core::PCWSTR;

const TRAY_CLASS_NAME: &str = "nvctl-overlay-tray";
const WM_TRAY_ICON: u32 = WM_APP + 1;
const WM_REMOTE_EXIT: u32 = WM_APP + 2;
const WM_REMOTE_RELOAD_CONFIG: u32 = WM_APP + 3;
const WM_REMOTE_TOGGLE_VISIBLE: u32 = WM_APP + 4;
const WM_REMOTE_GET_VISIBLE: u32 = WM_APP + 5;

const HOTKEY_ID: i32 = 1;
const TRAY_ICON_ID: u32 = 1;

const ID_TOGGLE: usize = 1001;
const ID_OPEN_MAIN: usize = 1002;
const ID_EXIT: usize = 1003;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct TrayContext {
    overlay: OverlayHandle,
    on_exit: Box<dyn Fn() + Send + Sync>,
}

static TRAY_CTX: OnceLock<TrayContext> = OnceLock::new();

/// Sends a clean exit message to a running `nvctl overlay` process via its hidden tray window.
pub fn request_running_overlay_exit() -> bool {
    let class_wide: Vec<u16> = TRAY_CLASS_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR(class_wide.as_ptr()), PCWSTR::null()) {
            if !hwnd.0.is_null() {
                let _ = PostMessageW(Some(hwnd), WM_REMOTE_EXIT, WPARAM(0), LPARAM(0));
                return true;
            }
        }
    }
    false
}

/// Notifies a running `nvctl overlay` process to reload `overlay_settings.json` live.
pub fn request_running_overlay_reload() -> bool {
    let class_wide: Vec<u16> = TRAY_CLASS_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR(class_wide.as_ptr()), PCWSTR::null()) {
            if !hwnd.0.is_null() {
                let _ = PostMessageW(Some(hwnd), WM_REMOTE_RELOAD_CONFIG, WPARAM(0), LPARAM(0));
                return true;
            }
        }
    }
    false
}

/// Toggles visibility of a running `nvctl overlay` process and returns the new visibility state.
pub fn request_running_overlay_toggle() -> Option<bool> {
    let class_wide: Vec<u16> = TRAY_CLASS_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR(class_wide.as_ptr()), PCWSTR::null()) {
            if !hwnd.0.is_null() {
                let mut result: usize = 0;
                let ok = SendMessageTimeoutW(
                    hwnd,
                    WM_REMOTE_TOGGLE_VISIBLE,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG,
                    150,
                    Some(&mut result),
                );
                if ok.0 != 0 {
                    return Some(result != 0);
                }
            }
        }
    }
    None
}

/// Queries whether a running `nvctl overlay` process is currently visible.
pub fn query_running_overlay_visible() -> Option<bool> {
    let class_wide: Vec<u16> = TRAY_CLASS_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR(class_wide.as_ptr()), PCWSTR::null()) {
            if !hwnd.0.is_null() {
                let mut result: usize = 0;
                let ok = SendMessageTimeoutW(
                    hwnd,
                    WM_REMOTE_GET_VISIBLE,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG,
                    150,
                    Some(&mut result),
                );
                if ok.0 != 0 {
                    return Some(result != 0);
                }
            }
        }
    }
    None
}

/// Starts the Win32 system tray icon + global `Ctrl+Shift+O` hotkey loop on a background thread.
pub fn start_overlay_tray(overlay: OverlayHandle, on_exit: impl Fn() + Send + Sync + 'static) {
    let _ = TRAY_CTX.set(TrayContext {
        overlay,
        on_exit: Box::new(on_exit),
    });

    thread::spawn(move || unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None)
            .map(|m| HINSTANCE(m.0))
            .unwrap_or_default();

        let class_wide: Vec<u16> = TRAY_CLASS_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinst,
            lpszClassName: PCWSTR(class_wide.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_wide.as_ptr()),
            PCWSTR(class_wide.as_ptr()),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            None,
        ) else {
            return;
        };

        // Register Ctrl+Shift+O global hotkey bound to this window
        let mods = HOT_KEY_MODIFIERS(MOD_CONTROL.0 | MOD_SHIFT.0 | MOD_NOREPEAT.0);
        let _ = RegisterHotKey(Some(hwnd), HOTKEY_ID, mods, b'O' as u32);

        // Create crisp scaled-down GPU turbine tray icon sized for current DPI
        let hicon = icon::create_tray_hicon();

        let mut nid = NOTIFYICONDATAW::default();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ICON_ID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_ICON;
        nid.hIcon = hicon;

        let tip = "nvctl Overlay (Ctrl+Shift+O)";
        for (dst, src) in nid.szTip.iter_mut().zip(tip.encode_utf16()) {
            *dst = src;
        }
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID);
        if !hicon.0.is_null() {
            let _ = DestroyIcon(hicon);
        }

        if let Some(ctx) = TRAY_CTX.get() {
            (ctx.on_exit)();
        }
    });
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HOTKEY if wparam.0 as i32 == HOTKEY_ID => {
            if let Some(ctx) = TRAY_CTX.get() {
                ctx.overlay.toggle();
            }
            LRESULT(0)
        }
        WM_TRAY_ICON => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == WM_LBUTTONUP {
                if let Some(ctx) = TRAY_CTX.get() {
                    ctx.overlay.toggle();
                }
            } else if ev == WM_RBUTTONUP {
                unsafe { show_context_menu(hwnd) };
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wparam.0 & 0xFFFF;
            match cmd {
                ID_TOGGLE => {
                    if let Some(ctx) = TRAY_CTX.get() {
                        ctx.overlay.toggle();
                    }
                }
                ID_OPEN_MAIN => {
                    if let Ok(exe) = std::env::current_exe() {
                        let _ = Command::new(exe)
                            .creation_flags(CREATE_NO_WINDOW)
                            .spawn();
                    }
                }
                ID_EXIT => {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_REMOTE_EXIT => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_REMOTE_RELOAD_CONFIG => {
            if let Some(ctx) = TRAY_CTX.get() {
                ctx.overlay.reload_settings();
            }
            LRESULT(0)
        }
        WM_REMOTE_TOGGLE_VISIBLE => {
            let visible = TRAY_CTX
                .get()
                .map(|ctx| {
                    ctx.overlay.toggle();
                    ctx.overlay.is_visible()
                })
                .unwrap_or(false);
            LRESULT(if visible { 1 } else { 0 })
        }
        WM_REMOTE_GET_VISIBLE => {
            let visible = TRAY_CTX
                .get()
                .map(|ctx| ctx.overlay.is_visible())
                .unwrap_or(false);
            LRESULT(if visible { 1 } else { 0 })
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn show_context_menu(hwnd: HWND) {
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };

    let visible = TRAY_CTX
        .get()
        .map(|c| c.overlay.is_visible())
        .unwrap_or(true);
    let toggle_label: Vec<u16> = if visible {
        "Hide Overlay (Ctrl+Shift+O)\0"
    } else {
        "Show Overlay (Ctrl+Shift+O)\0"
    }
    .encode_utf16()
    .collect();
    let open_label: Vec<u16> = "Open nvctl Settings\0".encode_utf16().collect();
    let exit_label: Vec<u16> = "Exit Overlay\0".encode_utf16().collect();

    unsafe {
        let _ = AppendMenuW(menu, MF_STRING, ID_TOGGLE, PCWSTR(toggle_label.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, ID_OPEN_MAIN, PCWSTR(open_label.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_EXIT, PCWSTR(exit_label.as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
    }
}
