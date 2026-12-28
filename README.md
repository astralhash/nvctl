# nvctl

A lightweight, native Windows GPU control utility for GeForce / RTX graphics cards, written in Rust ([GPUI](https://www.gpui.rs/) + NVML + NVAPI + ETW).

A fast, zero-bloat single executable combining interactive V/F undervolting, overclocking, firmware fan curve editing, anti-cheat-safe driver FPS limiting, an ETW performance overlay, optional FurMark auto-tuning, and full CLI support.

---

## Features

- **Overclocking & V/F Undervolting**
  - Adjust **Core Offset**, **Memory Offset (1:1)**, **Power Limit (W)**, **Core Voltage Boost (%)**, and **Max Clock Cap (MHz)** via sliders, exact numeric entry, or directly on the interactive **V/F Curve Grid**.
  - **Interactive V/F Grid** (`X = Core Clock`, `Y = Voltage`):
    - Drag the curve left/right to adjust **Core Offset** (`5 MHz` steps).
    - Drag the red **Max Clock Cap** curtain from the right edge (`15 MHz` steps; drag back to the right edge to unlock).
    - Live operating point dot plus an optional **Show trail** toggle for recent `(MHz, mV)` history.
  - **Live Efficiency Tracking**: Displays real-time `FPS / Watt` (e.g. `0.48 (84 FPS / 175 W)`). Clicking **Reset** captures a session-only stock baseline after a brief settle so you can see your live `% vs stock` efficiency gain as you tune (automatically cleared when the active game changes).
- **Hardware Firmware Fan Control**
  - Edit and upload a **3-point fan curve directly to GPU firmware** (persists even after `nvctl` exits, preserving VBIOS 0-RPM fan stop below P1), with automatic factory curve backup and one-click restore.
  - Also supports **Auto** and **Manual %** fan modes.
- **Anti-Cheat-Safe Global FPS Limiter**
  - Sets the native driver **Frame Rate Limiter (FRL)** and **Low Latency Mode** via NVAPI DRS—no DLL injection required.
- **ETW Performance Overlay**
  - Standalone, click-through transparent HUD (`Ctrl+Shift+O` to toggle, system tray icon) using Windows ETW (`DxgKrnl`) for anti-cheat-safe FPS/frametime measurement with DLSS/Frame Generation flip-plane awareness.
- **Named Presets & Apply on Startup**
  - Save, overwrite, load, and delete named presets (`%APPDATA%\nvctl\<name>.json`).
  - One-click **Apply on Startup** creates an elevated Windows Scheduled Task that re-applies your active profile on logon *and* wake from sleep.
- **Automated Stress Tuning (Optional)**
  - Iterative **FurMark 2** Auto-Tuner for Core OC, Memory OC, Core + Mem, or **V/F Undervolt**—logs every step and automatically recovers to safe clocks if a run crashes or reboots the PC.

---

## Requirements

- **OS:** Windows 10 / 11 (x64)
- **GPU:** NVIDIA GeForce / RTX GPU with official NVIDIA drivers installed (`nvml.dll` & `nvapi64.dll`)
- **Privileges:** `nvctl.exe` automatically requests Administrator elevation via Windows UAC on launch (required for clock offsets, power limits, max clock caps, ETW overlay, and startup task management).
- **Optional (Auto-Tune only):** [Geeks3D FurMark 2](https://geeks3d.com/furmark/) installed in a standard location, available on `PATH`, or pointed to via `FURMARK_PATH` / `--furmark`.

---

## Building from Source

Requires the [Rust toolchain](https://rustup.rs/) (edition 2024 / Rust 1.85+) on Windows:

```powershell
git clone https://github.com/astralhash/nvctl.git
cd nvctl
cargo build --release
```

The standalone binary is produced at `target\release\nvctl.exe`.

---

## Quick Start

### GUI
Launch `nvctl.exe` directly (it will prompt for UAC elevation automatically):

```powershell
.\target\release\nvctl.exe
```

### CLI
`nvctl` also works as a scriptable CLI when invoked with arguments:

```powershell
# Print live GPU telemetry, offsets, fans, and FPS cap
nvctl status

# Undervolt: +180 MHz core offset with a 2700 MHz boost cap
nvctl oc --core 180 --max-clock 2700

# Reset OC, voltage boost, cap, and power limit to stock
nvctl oc --reset

# Upload a 3-point firmware fan curve (temp°C:speed%)
nvctl fan firmware 55:30 75:60 85:90

# Set global driver FPS cap + Low Latency Mode
nvctl fps 141 --low-latency on

# Save / apply a named preset
nvctl profile save quiet-uv
nvctl profile apply quiet-uv

# Enable / disable elevated apply-on-logon & wake-from-sleep task
nvctl startup enable
nvctl startup disable

# Launch only the standalone ETW performance overlay (Ctrl+Shift+O to toggle)
nvctl overlay

# Run V/F undervolt auto-tune using FurMark 2
nvctl autotune --target efficiency --furmark "C:\Path\To\furmark.exe"
```

Run `nvctl --help` or `nvctl <subcommand> --help` for all options (including `--gpu <index>` for multi-GPU systems).

---

## Configuration & Logs

All files are stored per-user under `%APPDATA%\nvctl\`:

| File | Purpose |
| :--- | :--- |
| `default.json` | Last applied profile (used by **Apply on Startup**) |
| `<preset>.json` | User-saved named presets |
| `factory_curve.json` | One-time backup of your GPU's stock firmware fan curve |
| `autotune_state.json` / `autotune.log` | Crash-recovery state and step history for Auto-Tune |
| `last_apply.log` | Result of the most recent profile application |

---

## Disclaimer & Trademarks

**Use entirely at your own risk.** This software has only been tested on a single machine. Modifying GPU clocks, voltages, power limits, firmware fan curves, or driver settings can cause system instability, crashes, data loss, or hardware damage. This software is provided "as is", without warranty of any kind, and the author takes **no responsibility or liability** for any issues or damages resulting from its use. Always test stability thoroughly before enabling **Apply on Startup**.

NVIDIA®, GeForce®, RTX™, and DLSS™ are trademarks or registered trademarks of NVIDIA Corporation. `nvctl` is an independent, unofficial open-source project and is not affiliated with, endorsed by, or sponsored by NVIDIA Corporation.

## License

Licensed under the [MIT License](LICENSE).
