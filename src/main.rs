#![cfg_attr(windows, windows_subsystem = "windows")]

mod autotune;
mod cli;
mod etw;
mod fallback;
mod gpu;
mod icon;
mod metrics;
mod nvapi;
mod nvml;
mod overlay;
mod profile;
mod startup;
mod tray;
mod ui;

use anyhow::Result;
use clap::Parser;
use cli::{Cli, Command};

#[cfg(windows)]
fn attach_parent_console_if_cli() {
    // Only attach to a parent terminal when invoked with CLI arguments (e.g. `nvctl status` or `--help`).
    // Launching `nvctl.exe` directly opens only the GPUI window with no console window.
    if std::env::args_os().len() > 1 {
        const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
        unsafe {
            if let Ok(k32) = libloading::Library::new("kernel32.dll") {
                if let Ok(attach) =
                    k32.get::<unsafe extern "system" fn(u32) -> i32>(b"AttachConsole\0")
                {
                    let _ = attach(ATTACH_PARENT_PROCESS);
                }
            }
        }
    }
}

#[cfg(windows)]
fn relaunch_elevated() -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{HSTRING, PCWSTR};

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let args: String = std::env::args_os()
        .skip(1)
        .map(|a| {
            let s = a.to_string_lossy();
            if s.contains(' ') || s.contains('"') || s.is_empty() {
                format!("\"{}\"", s.replace('"', "\\\""))
            } else {
                s.into_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");

    let verb = HSTRING::from("runas");
    let file = HSTRING::from(exe.as_os_str());
    let params = HSTRING::from(&args);
    let params_ptr = if args.is_empty() {
        PCWSTR::null()
    } else {
        PCWSTR::from_raw(params.as_ptr())
    };

    let res = unsafe {
        ShellExecuteW(
            Some(HWND::default()),
            PCWSTR::from_raw(verb.as_ptr()),
            PCWSTR::from_raw(file.as_ptr()),
            params_ptr,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW returns an HINSTANCE > 32 on success
    (res.0 as isize) > 32
}

fn main() -> Result<()> {
    #[cfg(windows)]
    attach_parent_console_if_cli();

    let args = Cli::parse();

    #[cfg(windows)]
    if !gpu::is_admin() {
        // Re-launch elevated via UAC and exit this non-elevated process (whether accepted or cancelled).
        let _ = relaunch_elevated();
        return Ok(());
    }

    match args.command {
        None | Some(Command::Gui) => ui::run_gui(args.gpu),
        Some(Command::Overlay { wait_for_3d }) => {
            overlay::run_standalone_overlay(args.gpu, wait_for_3d)
        }
        Some(cmd) => cli::run_cli(args.gpu, cmd),
    }
}
