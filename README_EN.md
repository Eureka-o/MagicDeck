[简体中文](README.md) | **English**

# MagicDeck

![Version](https://img.shields.io/badge/version-0.9.0-blue)
![License](https://img.shields.io/badge/license-GPL--3.0-orange)
![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0078D4)
![Stack](https://img.shields.io/badge/built%20with-Rust%20%2B%20WinUI%203%20%2F%20Direct2D-DEA584)

<p align="center">
  <img src="docs/poster.jpg" alt="MagicDeck v0.5.0 Poster" width="100%" />
</p>

A lightweight, native Windows 10/11 hardware control center for HONOR and HUAWEI laptops, built in pure Rust with WinUI 3 and Direct2D.

Built as a single standalone native binary without .NET, Electron, or WebView2 runtimes, designed to stay unobtrusively resident in the system tray with minimal memory footprint.

> **Notice**: This tool accesses low-level BIOS/WMI controls, fan curves, GPU overclocking, system cleanup, and OEM service takeover. Please read the [Safety & Disclaimer](#safety--disclaimer) section before use.

---

## UI Preview

<p align="center">
  <img src="docs/preview.jpg" alt="MagicDeck UI Preview (Main Window, Capsule OSD, and Tray Menu)" width="100%" />
</p>

<sub>Note: Illustrative preview of the Fluent Dark Mica main window, Direct2D capsule OSD overlay, and system tray quick menu.</sub>

---

## Feature-by-Feature Overview

### 1. Home Overview
- Displays hardware specs, live AC/battery wattage, battery health, CPU/GPU temperatures, fan speeds, active performance mode, and graphics output state at a glance.
- Provides quick actions and contextual status hints across common controls.

### 2. Performance Modes, Hunter Gear Tuning & Power Settings
- **Laptop Performance Modes & 5-Gear Hunter Tuning**: Switch between **Smart (Balanced)**, **Performance**, and **Hunter** modes. In Hunter mode, select across **5 hardware SPPM performance gears** (`Gear 1 Quiet`, `Gear 2 Cool`, `Gear 3 Balanced`, `Gear 4 Aggressive`, `Gear 5 Full Speed`; WMI `0x07 0x0D` index `0..=4`), with Fn+P hotkey sync, automatic AC preference restoration, and clear guardrails when on battery (`< 20%`) or underpowered chargers (`< 90 W`).
- **Windows Power Mode**: Switch Windows 11 power mode overlays (**Best power efficiency** / **Balanced** / **Best performance**), stored separately by Windows for AC and battery (ensuring the base Balanced scheme is active so overlays take effect).
- **CPU Boost, iGPU & Battery Saver**: Choose `Full`, `Gaming (≤ 3.6 GHz)`, `Efficient`, or `Off` CPU Turbo Boost policies, Intel/AMD iGPU power modes (`battery` / `balanced` / `performance`), Windows Adaptive Brightness, DC hibernate timeout, Windows Battery Saver threshold, and Extended Battery Auto-Saver.
- **Per-App Profiles (`.exe`)**: Automatically switch performance mode, CPU Turbo Boost, and refresh rate when chosen games or apps come into focus.

### 3. GPU MUX & NVIDIA Overclocking
- **GPU MUX Control**: Switch between Smart, Hybrid (dual GPU), Integrated-only (hot-unplug dGPU), or Discrete-only output via `MNDevice` IOCTL and BIOS where supported.
- **NVIDIA Tuning (NVAPI)**: Adjust core clock offset (`0..200 MHz`), memory clock offset (`0..500 MHz`), TGP wattage cap (`60..115 W`), temp limit (`75..87 °C`), CPU wattage cap (`30..160 W`), driver FPS cap (`30`–`240 FPS`), and apply-on-boot behavior.

### 4. Cooling Monitor & Custom Fan Curves
- **Thermal Telemetry & Boost**: Monitor CPU/GPU temps and dual fan speeds, trigger full-speed cooling, or run fan dust-cleaning cycles on supported BIOS firmware.
- **10-Point Custom Fan Curves**: Switch between `Default`, `Quiet`, `Cool`, and `Custom` across the `74°C`–`101°C` grid with enforced hardware safety minimums.

### 5. Battery Guard & Charge Limits
- **Charge Presets**: Choose **Home (`40–70%`)**, **Office (`70–90%`)**, **Travel (`95–100%`)**, **Off (`0–100%`)**, or a custom start/stop percentage window.
- **One-Time Top-Up & Fast Charge**: Enable "Charge to 100% once", toggle `Charge Turbo` on supported models, and check battery health percentage.

### 6. Display, Refresh Rate & Vision Helpers
- **Refresh Rate Switching**: Quickly toggle supported panel refresh rates or enable automatic battery drop to `60 Hz`.
- **Color Profiles & Eye Care**: Switch `Native`, `sRGB`, `Display P3`, and `AdobeRGB` color spaces (when Intel `ControlLib.dll` is present in Hybrid/iGPU mode), adjust Shadow Boost, or load custom ICC profiles.
- **Black Curtain & Keep Awake**: Blank the internal screen without suspending background jobs, and toggle Keep Awake when needed.

### 7. Keyboard Backlight, Hotkeys & Peripherals
- **Keyboard Backlight**: Set `Off`, `Dim`, `Bright`, or `Auto` levels, idle timeout (`15s`–`300s`), time-of-day schedules, system dark/light theme sync, and auto-off on lock screen or low battery (supports both modern and legacy MateBook/MagicBook WMI commands).
- **Fn Lock & Custom Hotkeys**: Toggle Fn lock and remap `F10`, `F11`, and `F12` key actions.
- **Peripherals & Audio**: Control touchpad state (including auto-disable when an external mouse is attached), edge brightness/volume gestures, knuckle snip, camera, mic mute, Wi-Fi, and spatial audio.

### 8. OEM Compatibility & Direct2D Capsule OSD
- **Three Compatibility Modes**: Choose **Full Takeover (`full`)**, **Auto Yield (`auto`)**, or **Always Yield (`yield`)** relative to official HONOR/HUAWEI PC Manager and OSD/update services.
- **Direct2D Capsule OSD**: Floating layered HUD overlay providing instant visual feedback for Fn keys, power modes, backlight changes, and non-standard USB-C charger alerts.

### 9. Disk Cleaner & Space Analysis
- Scans 52 system, browser, developer-tool, and desktop app cache categories with pre-execution file-identity verification, recent-write protection, and lock-file skipping.
- Includes Windows **WinSxS analysis & DISM repair prompts**, redundant third-party driver cleanup, explicit Recycle Bin confirmation, and large-file space analysis.

### 10. Memory Trim
- Implements an **8-region Windows NT kernel purge pipeline** in pure Rust (architecturally inspired by Mem Reduct), offering Light, Standard, and Deep manual presets (optionally bound to middle-click on the tray icon).
- Excludes critical system and anti-cheat processes and protects the active game process tree during in-game trims, reporting exact before/after memory usage and percentage in both the main window and capsule OSD.

### 11. Auto Theme (SolarSwitch P5)
- Automatically switches Windows light and dark themes using local sunrise/sunset calculation (with WinRT geolocation) or fixed schedules.
- Supports 1-hour postpone, skip-once, reset-to-default, and automatic light/dark mouse cursor scheme switching, with EN/ZH/RU localization.

### 12. Windows Security Center
- Provides on-demand health inspection for Windows Security Center, Microsoft Defender, and Firewall status with quick links to system security pages. Bundles no AV engine and runs no background polling daemon.

### 13. Game Mode & Enhanced Monitoring HUD
- Uses a `GameBoost > GameThrottle` process lease arbiter with in-game manual override detection, ordered exit recovery, and game-mode-only NVIDIA P0 overclocking with readback verification and safe `NvAPI_Unload`.
- The injection-free ETW + Direct2D HUD displays live FPS, 1% Low FPS, weighted CPU frequency, and system statistics with windowed client-area attachment and hot rebinding.

### 14. Driver Backup & Self-Test Diagnostics
- Inspect BIOS/device/driver profiles, jump to official laptop support pages, and back up local drivers in one click.
- Supports settings backup/import (compatible with legacy `H-Super` backups), read-only `--self-test`, and `--version` metadata output.

### 15. Themes, Localization & Tray Customization
- Uses native WinUI 3 controls (including dynamic-width `ComboBox` controls and consistent corner-radius styling) with `Mica`, `Acrylic`, and `Solid` backdrops and System/Light/Dark themes.
- Core settings and Auto Theme views support English, Simplified Chinese, and Russian. Newer WinUI pages (`security`, `cleaner`, `popup_blocker`, `game_mode`) are currently Chinese-UI-first.
- Supports customizable tray menu entries with faster menu opening and improved autostart reliability.

---

## Installation & Usage

### Download & Run
1. Download the standalone `MagicDeck.exe` from [Releases](https://github.com/Eureka-o/MagicDeck/releases) and verify it against `SHA256SUMS.txt` if desired.
2. `MagicDeck.exe` includes a built-in native self-installer, updater, and uninstaller (matching H-Super's setup options): run it directly with administrator privileges to deploy into `%ProgramFiles%\MagicDeck` and start silently in the tray without any separate installer wrapper.

### CLI Flags

| Flag | Description |
| --- | --- |
| `--version` / `-V` | Print SemVer, Git commit hash, and build date |
| `--tray` | Start in background system tray daemon mode |
| `--window [page]` | Open the main window (`home`, `performance`, `gpu`, `cooling`, `game_mode`, `battery_display`, `auto_theme`, `input`, `cleaner`, `security`, `popup_blocker`, `drivers`, `system`) |
| `--self-test` | Run read-only diagnostics across WMI, Direct2D, i18n, and memory without modifying settings |
| `--takeover-oem` / `--restore-oem` | Take over or restore OEM PC Manager / OSD services |
| `--install [opts]` / `--uninstall [opts]` | Run installer or uninstaller actions |

---

## Building from Source

Requirements: Windows 10/11 x64 and Rust toolchain (`2021` edition).

```powershell
# Run unit tests (default features include ui-winui and auto-theme-p5)
cargo test --locked

# Build standalone release binary (target\release\MagicDeck.exe)
cargo build --locked --release
```

---

## Safety & Disclaimer

1. **Non-Affiliation**: MagicDeck is an independent open-source project and is not affiliated with, authorized by, or endorsed by HONOR, HUAWEI, Microsoft, NVIDIA, Intel, or any hardware manufacturer.
2. **Hardware & Overclocking Risk**: Performance presets (including 5-gear Hunter mode), CPU/GPU power & temperature limits, NVIDIA core/memory offsets, custom fan curves, and GPU MUX switching operate via low-level BIOS/WMI, IOCTL, or driver APIs. Improper settings may cause instability, BSODs, thermal throttling, reduced hardware lifespan, or warranty implications. Operate strictly within your laptop's thermal capabilities.
3. **Cleanup & System Maintenance Risk**: Disk Cleaner (including WinSxS diagnostics, redundant driver removal, and app cache cleanup) and Memory Trim modify or remove local files, registry entries, and driver states. Back up important data beforehand and double-check all manual selections before execution.
4. **OEM Service Takeover & Rollback**: Enabling Full Takeover (or `--takeover-oem`) alters official OEM PC Manager, OSD, and update service startup states to prevent hotkey/power-mode conflicts. You can revert to factory services from Settings or by running `MagicDeck.exe --restore-oem` (required before uninstallation if takeover backup exists).
5. **No Warranty (AS-IS)**: Provided under the **GNU General Public License v3.0 only (`GPL-3.0-only`)** on an "AS IS" basis without warranties of any kind, express or implied. The authors and contributors assume no liability for any direct or indirect hardware damage, data loss, or system downtime resulting from use of this software.

---

## Acknowledgments & License

MagicDeck builds upon and gratefully acknowledges the following open-source repositories:

- **[H-Super](https://github.com/gregsuper/H-Super)** (`GPL-3.0-only`) — core pure-Rust Win32 / Direct2D architecture, HONOR/HUAWEI ACPI WMI & HID implementations, Direct2D capsule OSD, fan curves, display controls, localization tables, and self-installer workflows.
- **[art14-helper](https://github.com/hrach-gevorgyan/art14-helper)** by `hrach-gevorgyan` (`GPL-3.0`) — pioneering HONOR MagicBook ACPI-WMI / Goodix HID research and open-source utility concept.
- **[G-Helper](https://github.com/seerge/g-helper)** by `seerge` (`GPL-3.0`) — lightweight single-binary OEM control center philosophy, charge protection presets, and tray ergonomics.
- **[SolarSwitch](https://github.com/Eureka-o/SolarSwitch)** by `Eureka-o` (`MIT`, commit `0485897df21e01a13334a5274c844890be425dee`) — solar sunrise/sunset calculation, Personalize provider, and light/dark cursor scheme switching; see `src/features/auto_theme/SOLARSWITCH-LICENSE.txt`.
- **[Mem Reduct](https://github.com/henrypp/memreduct)** by `Henry++` (`GPL-3.0`) — architectural reference for the 8-region Windows NT kernel memory cleanup pipeline, independently implemented in Rust.
- **Rust Ecosystem Crates**: `windows`, `windows-sys`, `windows-reactor`, `semver`, `serde`, `serde_json`, `chrono`, and `embed-resource`.

MagicDeck is licensed under the **GNU General Public License v3.0 only (`GPL-3.0-only`)**. See [LICENSE](LICENSE) for full terms, [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) for third-party notices, and [SIGNING.md](SIGNING.md) for our Code Signing Policy.
