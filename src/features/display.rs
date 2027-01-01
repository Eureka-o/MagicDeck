use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::win32::{self, DisplayInfo};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayState {
    pub info: Option<DisplayInfo>,
    pub auto_rate: bool,
    pub saved_rate: Option<u32>,
    pub color_mode: String,
    pub native_white: bool,
    pub color_supported: bool,
    pub external_monitor_connected: bool,
    pub external_only: bool,
    pub black_curtain_active: bool,
    pub drr_enabled: bool,
    /// "off" | "soft" | "strong"
    pub shadow_boost: String,
    pub custom_icc_name: Option<String>,
}

pub fn is_color_supported() -> bool {
    static HAS_INTEL_CLIB: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let has_intel = *HAS_INTEL_CLIB.get_or_init(|| unsafe {
        windows::Win32::System::LibraryLoader::LoadLibraryW(windows::core::w!("ControlLib.dll"))
            .map(|h| {
                let _guard = win32::LibGuard(h);
                true
            })
            .unwrap_or(false)
    });
    has_intel && crate::features::gpu_mux::read_status().effective_mode != "Discrete"
}

pub fn read_state() -> DisplayState {
    let info = win32::get_built_in_display_info();
    let auto_rate = registry::read_hkcu_flag(H_SUPER_KEY, "Display.AutoRate").unwrap_or(false);
    let saved_rate = registry::read_hkcu_dword(H_SUPER_KEY, "Display.RefreshRate");
    let color_mode = match registry::read_hkcu_dword(H_SUPER_KEY, "Display.ColorMode") {
        Some(1) => "sRGB",
        Some(2) => "DisplayP3",
        Some(3) => "AdobeRGB",
        _ => "Native",
    }
    .to_string();
    let native_white =
        registry::read_hkcu_flag(H_SUPER_KEY, "Display.NativeWhite").unwrap_or(true);

    DisplayState {
        info,
        auto_rate,
        saved_rate,
        color_mode,
        native_white,
        color_supported: is_color_supported(),
        external_monitor_connected: is_external_monitor_connected(),
        external_only: is_external_only_active(),
        black_curtain_active: is_black_curtain_active(),
        drr_enabled: is_drr_enabled(),
        shadow_boost: current_shadow_boost(),
        custom_icc_name: registry::read_hkcu_string(H_SUPER_KEY, "Display.CustomIccName"),
    }
}

pub fn set_refresh_rate(hz: u32) -> Result<(), String> {
    let _transition = crate::features::power_tuning::acquire_power_transition_lock()?;
    registry::write_hkcu_flag(H_SUPER_KEY, "Display.AutoRate", Some(false))?;
    registry::write_hkcu_dword(H_SUPER_KEY, "Display.RefreshRate", Some(hz))?;
    win32::set_built_in_refresh_rate(hz)
}

/// Applies a refresh rate temporarily without overwriting saved auto/manual display preferences.
pub fn set_refresh_rate_ephemeral(hz: u32) -> Result<(), String> {
    let _transition = crate::features::power_tuning::acquire_power_transition_lock()?;
    win32::set_built_in_refresh_rate_ephemeral(hz)
}

pub fn next_refresh_rate(available: &[u32], current: Option<u32>) -> Option<u32> {
    let mut rates = available.to_vec();
    rates.sort_unstable();
    rates.dedup();
    if rates.is_empty() {
        return None;
    }
    let cur = current.unwrap_or(rates[0]);
    Some(match rates.iter().position(|&r| r == cur) {
        Some(idx) => rates[(idx + 1) % rates.len()],
        None => rates[0],
    })
}

/// Cycles to the next supported refresh rate (e.g. 60 -> 90 -> 120 -> 60) for Fn+R.
pub fn cycle_refresh_rate() -> Result<u32, String> {
    let info = win32::get_built_in_display_info()
        .ok_or_else(|| "Built-in display not found".to_string())?;
    let next = next_refresh_rate(&info.available_hz, info.current_hz)
        .ok_or_else(|| "No refresh rates available".to_string())?;
    set_refresh_rate(next)?;
    Ok(next)
}

pub fn set_auto_rate(auto: bool) -> Result<(), String> {
    let _transition = crate::features::power_tuning::acquire_power_transition_lock()?;
    registry::write_hkcu_flag(H_SUPER_KEY, "Display.AutoRate", Some(auto))?;
    if auto {
        if let Some(info) = win32::get_built_in_display_info() {
            let plugged = win32::get_power_state().plugged_in;
            let wanted = if plugged { info.highest_hz } else { 60 };
            if wanted > 0 {
                let _ = win32::set_built_in_refresh_rate(wanted);
            }
        }
    }
    Ok(())
}

pub fn color_mode_to_dword(mode: &str) -> u32 {
    match mode.to_ascii_lowercase().as_str() {
        "srgb" => 1,
        "displayp3" | "p3" => 2,
        "adobergb" => 3,
        _ => 0,
    }
}

pub fn dword_to_color_mode(val: Option<u32>) -> &'static str {
    match val {
        Some(1) => "sRGB",
        Some(2) => "DisplayP3",
        Some(3) => "AdobeRGB",
        _ => "Native",
    }
}

pub fn set_color_mode(mode: &str) -> Result<(), String> {
    registry::write_hkcu_dword(H_SUPER_KEY, "Display.ColorMode", Some(color_mode_to_dword(mode)))
}

pub fn set_native_white(on: bool) -> Result<(), String> {
    registry::write_hkcu_flag(H_SUPER_KEY, "Display.NativeWhite", Some(on))
}

static BLACK_CURTAIN_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static BLACK_CURTAIN_HWND: std::sync::atomic::AtomicIsize =
    std::sync::atomic::AtomicIsize::new(0);

pub fn is_black_curtain_active() -> bool {
    BLACK_CURTAIN_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
}

pub fn dismiss_black_curtain() {
    let raw = BLACK_CURTAIN_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if raw != 0 {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                windows::Win32::Foundation::HWND(raw as *mut _),
                windows::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }
}

pub fn toggle_black_curtain() {
    if is_black_curtain_active() {
        dismiss_black_curtain();
    } else {
        show_black_curtain();
    }
}

/// Checks if at least one external monitor is currently attached (using DisplayConfig).
pub fn is_external_monitor_connected() -> bool {
    use windows::Win32::Devices::Display::{
        GetDisplayConfigBufferSizes, QueryDisplayConfig, DISPLAYCONFIG_MODE_INFO,
        DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY, QDC_ALL_PATHS,
    };
    const INTERNAL: i32 = 0x8000_0000u32 as i32; // DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
    const OTHER_INTERNAL: i32 = 11; // DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
    const LVDS: i32 = 6;
    const UDI_EMBEDDED: i32 = 13;

    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    unsafe {
        if GetDisplayConfigBufferSizes(QDC_ALL_PATHS, &mut path_count, &mut mode_count).is_err()
            || path_count == 0
        {
            return false;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        if QueryDisplayConfig(
            QDC_ALL_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
        .is_err()
        {
            return false;
        }
        paths[..path_count as usize].iter().any(|p| {
            let tech: DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY = p.targetInfo.outputTechnology;
            p.targetInfo.targetAvailable.as_bool()
                && !matches!(tech.0, INTERNAL | OTHER_INTERNAL | LVDS | UDI_EMBEDDED)
        })
    }
}

/// Returns true when the current display topology is External-Only (internal panel disabled).
pub fn is_external_only_active() -> bool {
    use windows::Win32::Devices::Display::{
        GetDisplayConfigBufferSizes, QueryDisplayConfig, DISPLAYCONFIG_MODE_INFO,
        DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_TOPOLOGY_EXTERNAL, DISPLAYCONFIG_TOPOLOGY_ID,
        QDC_DATABASE_CURRENT,
    };
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    let mut topology = DISPLAYCONFIG_TOPOLOGY_ID(0);
    unsafe {
        if GetDisplayConfigBufferSizes(QDC_DATABASE_CURRENT, &mut path_count, &mut mode_count)
            .is_err()
        {
            return false;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        if QueryDisplayConfig(
            QDC_DATABASE_CURRENT,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            Some(&mut topology),
        )
        .is_err()
        {
            return false;
        }
        topology == DISPLAYCONFIG_TOPOLOGY_EXTERNAL
    }
}

/// Switches between External-Only (`external_only = true`) and Extend (`external_only = false`).
pub fn set_external_only(external_only: bool) -> Result<(), String> {
    use windows::Win32::Devices::Display::{
        SetDisplayConfig, SDC_APPLY, SDC_TOPOLOGY_EXTEND, SDC_TOPOLOGY_EXTERNAL,
    };
    if external_only && !is_external_monitor_connected() {
        return Err("No external monitor connected".into());
    }
    let flags = SDC_APPLY
        | if external_only {
            SDC_TOPOLOGY_EXTERNAL
        } else {
            SDC_TOPOLOGY_EXTEND
        };
    let rc = unsafe { SetDisplayConfig(None, None, flags) };
    if rc != 0 {
        return Err(format!("SetDisplayConfig failed: {rc}"));
    }
    Ok(())
}

/// Shows a fullscreen black curtain overlay at 0% brightness without putting the laptop to sleep.
/// Any keypress or mouse click dismisses the curtain and restores brightness.
pub fn show_black_curtain() {
    use std::sync::atomic::Ordering;
    if BLACK_CURTAIN_ACTIVE.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        run_black_curtain_window();
        BLACK_CURTAIN_ACTIVE.store(false, Ordering::SeqCst);
    });
}

fn run_black_curtain_window() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, DrawTextW, EndPaint, FillRect, GetStockObject, SetBkMode, SetTextColor,
        BLACK_BRUSH, DT_CENTER, DT_SINGLELINE, DT_VCENTER, HBRUSH, PAINTSTRUCT, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, SetFocus};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
        GetMessageW, GetSystemMetrics, KillTimer, LoadCursorW, PostQuitMessage, RegisterClassW,
        SetForegroundWindow, SetTimer, ShowCursor, ShowWindow, TranslateMessage, IDC_ARROW, MSG,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOW,
        WM_ACTIVATEAPP, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDBLCLK,
        WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN,
        WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };

    const TIMER_HINT_HIDE: usize = 1;
    const TIMER_KEY_WATCH: usize = 2;
    static SHOW_HINT: AtomicBool = AtomicBool::new(true);

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let close_curtain = || {
            let _ = KillTimer(hwnd, TIMER_HINT_HIDE);
            let _ = KillTimer(hwnd, TIMER_KEY_WATCH);
            let _ = DestroyWindow(hwnd);
        };
        match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN
            | WM_RBUTTONUP | WM_MBUTTONDOWN | WM_CLOSE => {
                close_curtain();
                LRESULT(0)
            }
            WM_ACTIVATEAPP if wparam.0 == 0 => {
                close_curtain();
                LRESULT(0)
            }
            WM_KILLFOCUS => {
                close_curtain();
                LRESULT(0)
            }
            WM_TIMER => {
                if wparam.0 == TIMER_HINT_HIDE {
                    SHOW_HINT.store(false, Ordering::SeqCst);
                    let _ = KillTimer(hwnd, TIMER_HINT_HIDE);
                    let _ = windows::Win32::Graphics::Gdi::InvalidateRect(hwnd, None, false);
                } else if wparam.0 == TIMER_KEY_WATCH {
                    // Failsafe exit if focus was stolen by an external notification toast
                    if GetAsyncKeyState(0x1B) < 0 || GetAsyncKeyState(0x20) < 0 {
                        close_curtain();
                    }
                }
                LRESULT(0)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let _ = FillRect(hdc, &rc, HBRUSH(GetStockObject(BLACK_BRUSH).0));
                if SHOW_HINT.load(Ordering::SeqCst) {
                    let _ = SetBkMode(hdc, TRANSPARENT);
                    let _ = SetTextColor(hdc, windows::Win32::Foundation::COLORREF(0x0080_8080));
                    let mut txt: Vec<u16> = "黑屏幕布已开启 · 按 ESC / 任意键或点击屏幕退出"
                        .encode_utf16()
                        .collect();
                    let _ = DrawTextW(
                        hdc,
                        &mut txt,
                        &mut rc,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                }
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_DESTROY => {
                BLACK_CURTAIN_HWND.store(0, Ordering::SeqCst);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    SHOW_HINT.store(true, Ordering::SeqCst);
    let prev_brightness = crate::native::wmi::read_display_brightness();
    let _ = crate::native::wmi::set_display_brightness(0);

    unsafe {
        let hinst = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
        let class_name = w!("MagicDeckBlackCurtain");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1920);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1080);

        if let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class_name,
            w!("MagicDeck Black Curtain"),
            WS_POPUP,
            x,
            y,
            w,
            h,
            None,
            None,
            hinst,
            None,
        ) {
            BLACK_CURTAIN_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(hwnd);
            let _ = SetTimer(hwnd, TIMER_HINT_HIDE, 2400, None);
            let _ = SetTimer(hwnd, TIMER_KEY_WATCH, 120, None);
            ShowCursor(false);

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            ShowCursor(true);
            BLACK_CURTAIN_HWND.store(0, Ordering::SeqCst);
        }
    }

    if let Some(b) = prev_brightness {
        let _ = crate::native::wmi::set_display_brightness(b);
    }
}

// ---- Windows 11 Dynamic Refresh Rate (DRR) ----

const DISPLAYCONFIG_PATH_BOOST_REFRESH_RATE: u32 = 0x0000_0008;

/// Returns true if Windows Dynamic Refresh Rate (DRR) is active on the built-in display path.
pub fn is_drr_enabled() -> bool {
    use windows::Win32::Devices::Display::{
        GetDisplayConfigBufferSizes, QueryDisplayConfig, DISPLAYCONFIG_MODE_INFO,
        DISPLAYCONFIG_PATH_INFO, QDC_ONLY_ACTIVE_PATHS,
    };
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    unsafe {
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
            .is_err()
            || path_count == 0
        {
            return false;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
        .is_err()
        {
            return false;
        }
        paths[..path_count as usize]
            .iter()
            .any(|p| (p.flags & DISPLAYCONFIG_PATH_BOOST_REFRESH_RATE) != 0)
    }
}

/// Toggles Windows 11 Dynamic Refresh Rate (DRR) on active internal display paths.
pub fn set_drr_enabled(enabled: bool) -> Result<(), String> {
    use windows::Win32::Devices::Display::{
        GetDisplayConfigBufferSizes, QueryDisplayConfig, SetDisplayConfig, DISPLAYCONFIG_MODE_INFO,
        DISPLAYCONFIG_PATH_INFO, QDC_ONLY_ACTIVE_PATHS, SDC_ALLOW_CHANGES, SDC_APPLY,
        SDC_SAVE_TO_DATABASE, SDC_USE_SUPPLIED_DISPLAY_CONFIG,
    };
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    unsafe {
        let sz_rc = GetDisplayConfigBufferSizes(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            &mut mode_count,
        );
        if sz_rc.0 != 0 {
            return Err(format!("GetDisplayConfigBufferSizes failed: {}", sz_rc.0));
        }
        if path_count == 0 {
            return Err("No active display paths found".into());
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let q_rc = QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        );
        if q_rc.0 != 0 {
            return Err(format!("QueryDisplayConfig failed: {}", q_rc.0));
        }

        for p in &mut paths[..path_count as usize] {
            if enabled {
                p.flags |= DISPLAYCONFIG_PATH_BOOST_REFRESH_RATE;
            } else {
                p.flags &= !DISPLAYCONFIG_PATH_BOOST_REFRESH_RATE;
            }
        }
        let rc = SetDisplayConfig(
            Some(&paths[..path_count as usize]),
            Some(&modes[..mode_count as usize]),
            SDC_APPLY
                | SDC_USE_SUPPLIED_DISPLAY_CONFIG
                | SDC_SAVE_TO_DATABASE
                | SDC_ALLOW_CHANGES,
        );
        if rc != 0 {
            return Err(format!("Windows DRR is not supported on this display/driver (code {rc})"));
        }
    }
    Ok(())
}

// ---- Shooter Shadow Boost (1D GDI Gamma Ramp) ----

static SHADOW_BOOST_STATE: std::sync::OnceLock<std::sync::Mutex<(String, Option<Vec<u16>>)>> =
    std::sync::OnceLock::new();

fn shadow_state() -> &'static std::sync::Mutex<(String, Option<Vec<u16>>)> {
    SHADOW_BOOST_STATE.get_or_init(|| std::sync::Mutex::new(("off".into(), None)))
}

pub fn current_shadow_boost() -> String {
    shadow_state()
        .lock()
        .map(|g| g.0.clone())
        .unwrap_or_else(|_| "off".into())
}

/// Builds a 256×3 (768-element) 16-bit GDI gamma ramp lifting dark shadows while preserving white (65535).
pub fn build_shadow_boost_ramp(level: &str) -> Vec<u16> {
    let mut ramp = vec![0u16; 768];
    let lower = level.trim().to_ascii_lowercase();
    if lower != "soft" && lower != "strong" {
        for i in 0..256 {
            let v = (i * 257) as u16;
            ramp[i] = v;
            ramp[256 + i] = v;
            ramp[512 + i] = v;
        }
        return ramp;
    }

    let (gamma, gamma_weight, toe_lift) = if lower == "strong" {
        (0.62_f64, 0.78_f64, 0.085_f64)
    } else {
        (0.78_f64, 0.72_f64, 0.045_f64)
    };
    let linear_weight = 1.0 - gamma_weight;

    let mut prev: u16 = 0;
    for i in 0..256 {
        let x = i as f64 / 255.0;
        let y = x.powf(gamma) * gamma_weight + x * linear_weight + toe_lift * (1.0 - x).powi(3);
        let scaled = if i == 255 {
            65535
        } else {
            (y.clamp(0.0, 1.0) * 65535.0).round() as u16
        };
        let v = scaled.max(prev);
        prev = v;
        ramp[i] = v;
        ramp[256 + i] = v;
        ramp[512 + i] = v;
    }
    ramp[255] = 65535;
    ramp[256 + 255] = 65535;
    ramp[512 + 255] = 65535;
    ramp
}

pub fn set_shadow_boost(level: &str) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{CreateDCW, DeleteDC};

    #[link(name = "gdi32")]
    extern "system" {
        fn GetDeviceGammaRamp(hdc: *mut std::ffi::c_void, lp_ramp: *mut u16) -> i32;
        fn SetDeviceGammaRamp(hdc: *mut std::ffi::c_void, lp_ramp: *const u16) -> i32;
    }

    let canonical = match level.trim().to_ascii_lowercase().as_str() {
        "soft" => "soft",
        "strong" => "strong",
        _ => "off",
    };
    let dev_name = win32::get_built_in_display_info()
        .map(|i| i.gdi_name)
        .unwrap_or_else(|| r"\\.\DISPLAY1".into());
    let dev_w: Vec<u16> = dev_name.encode_utf16().chain(std::iter::once(0)).collect();

    let mut guard = shadow_state()
        .lock()
        .map_err(|_| "Shadow boost lock poisoned".to_string())?;

    unsafe {
        let hdc = CreateDCW(PCWSTR::null(), PCWSTR(dev_w.as_ptr()), PCWSTR::null(), None);
        if hdc.is_invalid() {
            return Err("Could not open built-in display DC".into());
        }
        if canonical == "off" {
            let restore = guard
                .1
                .take()
                .unwrap_or_else(|| build_shadow_boost_ramp("off"));
            let ok = SetDeviceGammaRamp(hdc.0, restore.as_ptr()) != 0;
            let _ = DeleteDC(hdc);
            if !ok {
                return Err("SetDeviceGammaRamp failed to restore gamma".into());
            }
            guard.0 = "off".into();
            return Ok(());
        }

        if guard.1.is_none() {
            let mut baseline = vec![0u16; 768];
            if GetDeviceGammaRamp(hdc.0, baseline.as_mut_ptr()) != 0 {
                guard.1 = Some(baseline);
            }
        }
        let ramp = build_shadow_boost_ramp(canonical);
        let ok = SetDeviceGammaRamp(hdc.0, ramp.as_ptr()) != 0;
        let _ = DeleteDC(hdc);
        if !ok {
            return Err("Display driver blocked 1D gamma ramp (e.g. HDR/ACM active)".into());
        }
        guard.0 = canonical.into();
    }
    Ok(())
}

// ---- Per-User WCS .icc / .icm Color Profile Association ----

/// Installs and associates an `.icc`/`.icm` profile for the current user on the built-in display
/// via `mscms.dll` (works without Intel `ControlLib.dll` and on AMD/NVIDIA displays).
pub fn apply_custom_icc_profile(path: &str) -> Result<String, String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    let p = std::path::Path::new(path);
    if !p.is_file() {
        return Err("Selected ICC/ICM file does not exist".into());
    }
    let file_name = p
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .ok_or_else(|| "Invalid ICC/ICM file name".to_string())?;
    let dev_name = win32::get_built_in_display_info()
        .map(|i| i.gdi_name)
        .unwrap_or_else(|| r"\\.\DISPLAY1".into());

    type InstallFn = unsafe extern "system" fn(*const u16, *const u16) -> i32;
    type UsePerUserFn = unsafe extern "system" fn(*const u16, u32, i32) -> i32;
    type AssocFn = unsafe extern "system" fn(u32, *const u16, *const u16) -> i32;
    type SetDefFn = unsafe extern "system" fn(u32, *const u16, i32, i32, u32, *const u16) -> i32;

    const WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER: u32 = 1;
    const CLASS_MONITOR: u32 = 0x6D6E_7472; // 'mntr'
    const CPT_ICC: i32 = 0;
    const CPST_PERCEPTUAL: i32 = 0;

    unsafe {
        let dll_w: Vec<u16> = "mscms.dll".encode_utf16().chain(std::iter::once(0)).collect();
        let lib = win32::LibGuard(
            LoadLibraryW(PCWSTR(dll_w.as_ptr()))
                .map_err(|e| format!("Failed to load mscms.dll: {e}"))?,
        );
        let install: InstallFn = std::mem::transmute(
            GetProcAddress(lib.as_raw(), windows::core::s!("InstallColorProfileW"))
                .ok_or_else(|| "InstallColorProfileW missing".to_string())?,
        );
        let use_per_user: Option<UsePerUserFn> =
            GetProcAddress(lib.as_raw(), windows::core::s!("WcsSetUsePerUserProfiles"))
                .map(|p| std::mem::transmute(p));
        let assoc: AssocFn = std::mem::transmute(
            GetProcAddress(lib.as_raw(), windows::core::s!("WcsAssociateColorProfileWithDevice"))
                .ok_or_else(|| "WcsAssociateColorProfileWithDevice missing".to_string())?,
        );
        let set_def: Option<SetDefFn> =
            GetProcAddress(lib.as_raw(), windows::core::s!("WcsSetDefaultColorProfile"))
                .map(|p| std::mem::transmute(p));

        let path_w: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let name_w: Vec<u16> = file_name.encode_utf16().chain(std::iter::once(0)).collect();
        let dev_w: Vec<u16> = dev_name.encode_utf16().chain(std::iter::once(0)).collect();

        let _ = install(std::ptr::null(), path_w.as_ptr());
        if let Some(f) = use_per_user {
            let _ = f(dev_w.as_ptr(), CLASS_MONITOR, 1);
        }
        if assoc(WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER, name_w.as_ptr(), dev_w.as_ptr()) == 0 {
            return Err("Could not associate color profile with built-in display".into());
        }
        if let Some(f) = set_def {
            let _ = f(
                WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER,
                dev_w.as_ptr(),
                CPT_ICC,
                CPST_PERCEPTUAL,
                0,
                name_w.as_ptr(),
            );
        }
    }

    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Display.CustomIccName", Some(&file_name));
    Ok(file_name)
}

/// Disassociates the custom Per-User `.icc`/`.icm` profile from the built-in display.
pub fn reset_custom_icc_profile() -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    let Some(file_name) = registry::read_hkcu_string(H_SUPER_KEY, "Display.CustomIccName") else {
        return Ok(());
    };
    let dev_name = win32::get_built_in_display_info()
        .map(|i| i.gdi_name)
        .unwrap_or_else(|| r"\\.\DISPLAY1".into());

    type DisassocFn = unsafe extern "system" fn(u32, *const u16, *const u16) -> i32;
    const WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER: u32 = 1;

    unsafe {
        let dll_w: Vec<u16> = "mscms.dll".encode_utf16().chain(std::iter::once(0)).collect();
        if let Ok(hmod) = LoadLibraryW(PCWSTR(dll_w.as_ptr())) {
            let lib = win32::LibGuard(hmod);
            if let Some(p) =
                GetProcAddress(lib.as_raw(), windows::core::s!("WcsDisassociateColorProfileFromDevice"))
            {
                let disassoc: DisassocFn = std::mem::transmute(p);
                let name_w: Vec<u16> = file_name.encode_utf16().chain(std::iter::once(0)).collect();
                let dev_w: Vec<u16> = dev_name.encode_utf16().chain(std::iter::once(0)).collect();
                let _ = disassoc(
                    WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER,
                    name_w.as_ptr(),
                    dev_w.as_ptr(),
                );
            }
        }
    }
    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Display.CustomIccName", None);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_refresh_rates_sorted_and_deduplicated() {
        let rates = [165, 60, 120, 60, 165];
        assert_eq!(next_refresh_rate(&rates, Some(60)), Some(120));
        assert_eq!(next_refresh_rate(&rates, Some(120)), Some(165));
        assert_eq!(next_refresh_rate(&rates, Some(165)), Some(60));
        // Unknown current falls back to lowest
        assert_eq!(next_refresh_rate(&rates, Some(90)), Some(60));
        // Single rate stays on itself
        assert_eq!(next_refresh_rate(&[60], Some(60)), Some(60));
        // Empty list returns None
        assert_eq!(next_refresh_rate(&[], Some(60)), None);
    }

    #[test]
    fn maps_color_modes_roundtrip() {
        for (name, code) in [("Native", 0), ("sRGB", 1), ("DisplayP3", 2), ("AdobeRGB", 3)] {
            assert_eq!(color_mode_to_dword(name), code);
            assert_eq!(dword_to_color_mode(Some(code)), name);
        }
        assert_eq!(color_mode_to_dword("p3"), 2);
        assert_eq!(dword_to_color_mode(None), "Native");
        assert_eq!(dword_to_color_mode(Some(99)), "Native");
    }

    #[test]
    fn builds_monotonic_shadow_boost_ramps_preserving_white() {
        let off = build_shadow_boost_ramp("off");
        let soft = build_shadow_boost_ramp("soft");
        let strong = build_shadow_boost_ramp("strong");
        assert_eq!(off.len(), 768);
        assert_eq!(soft.len(), 768);
        assert_eq!(strong.len(), 768);

        // Dark tones lifted progressively: strong > soft > off
        assert!(strong[32] > soft[32]);
        assert!(soft[32] > off[32]);
        // Monotonic and white point preserved at 65535
        for ramp in [&off, &soft, &strong] {
            for i in 1..256 {
                assert!(ramp[i] >= ramp[i - 1]);
            }
            assert_eq!(ramp[255], 65535);
            assert_eq!(ramp[511], 65535);
            assert_eq!(ramp[767], 65535);
        }
    }
}
