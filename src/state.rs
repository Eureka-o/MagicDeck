use crate::features::{devices, display, keep_awake, keyboard_light, performance_mode, touchpad};
use crate::hardware::{sensors, specs};
use crate::maintenance::autostart;
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::{win32, wmi};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChargeState {
    pub current: Option<String>,
    pub chosen: Option<String>,
    pub once: bool,
    pub custom_start: u8,
    pub custom_end: u8,
    pub turbo_supported: bool,
    pub turbo_enabled: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyboardState {
    pub supported: bool,
    pub current: Option<String>,
    pub chosen: Option<String>,
    pub auto_supported: bool,
    pub idle_seconds: u16,
    pub schedule_enabled: bool,
    pub schedule_paused: bool,
    pub schedule_start_hour: u32,
    pub schedule_end_hour: u32,
    pub schedule_level: String,
    pub theme_enabled: bool,
    pub theme_paused: bool,
    pub theme_light_level: String,
    pub theme_dark_level: String,
    pub system_dark_mode: bool,
    pub off_on_lock: bool,
    pub off_on_low_battery: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HotkeysState {
    pub fn_mode: Option<String>,
    pub f10_action: String,
    pub f10_command: Option<String>,
    pub f11_action: String,
    pub f11_command: Option<String>,
    pub f12_action: String,
    pub f12_command: Option<String>,
    pub f11_f12_supported: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TouchpadState {
    pub present: bool,
    pub vibration: Option<String>,
    pub press_sensitivity: Option<String>,
    pub brightness_edge: bool,
    pub volume_edge: bool,
    pub knuckle_screenshot: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundState {
    pub spatial_supported: bool,
    pub spatial_audio: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceState {
    pub honor_supported: bool,
    pub hunter_supported: bool,
    pub honor_mode: String,
    pub ac_preferred_mode: String,
    pub restore_on_ac: bool,
    pub hunter_gear: u8,
    pub windows_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppPreferences {
    pub elevated: bool,
    pub autostart: bool,
    pub language: String,
    pub theme: String,
    pub effective_dark: bool,
    pub backdrop: String,
    pub tray_menu_style: String,
    pub ram_trim_tier: u8,
    pub installed: bool,
    pub is_installed_copy: bool,
    pub update_check: bool,
    pub version: String,
    pub version_display: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSnapshot {
    pub specs: specs::MachineSpecs,
    pub power: win32::PowerState,
    pub battery_watts: Option<f64>,
    pub battery_health: Option<win32::BatteryHealth>,
    pub sensors: sensors::SensorSnapshot,
    pub charge: ChargeState,
    pub keyboard: KeyboardState,
    pub hotkeys: HotkeysState,
    pub touchpad: TouchpadState,
    pub display: display::DisplayState,
    pub sound: SoundState,
    pub camera_off: bool,
    pub mic_muted: Option<bool>,
    pub touchscreen_supported: bool,
    pub touchscreen_off: bool,
    pub touchpad_enabled: bool,
    pub touchpad_disable_with_mouse: bool,
    pub wifi_enabled: Option<bool>,
    pub vbs_enabled: bool,
    pub osd_enabled: bool,
    pub bios_wmi_available: bool,
    pub lid_keep_ac: bool,
    pub lid_keep_dc: bool,
    pub lid_power_on_supported: bool,
    pub lid_power_on_enabled: bool,
    pub power_unlock_enabled: bool,
    pub performance: PerformanceState,
    pub power_tuning: crate::features::power_tuning::PowerTuningState,
    pub app_profiles: crate::features::app_profiles::AppProfilesState,
    pub pc_manager_compat: crate::features::pc_manager_compat::PcManagerCompatState,
    pub keep_awake: keep_awake::KeepAwakeState,
    pub gpu_mux: devices::GpuMuxStatus,
    pub cooling: crate::features::cooling::CoolingState,
    pub gpu_oc: crate::features::gpu_oc::GpuOcState,
    pub app: AppPreferences,
}

pub fn resolved_dark(theme_pref: &str) -> bool {
    match theme_pref {
        "dark" => true,
        "light" => false,
        _ => !win32::apps_use_light_theme(),
    }
}

pub fn read_appearance() -> (String, String, bool) {
    let theme = registry::read_hkcu_string(H_SUPER_KEY, "App.Theme")
        .filter(|t| matches!(t.as_str(), "system" | "light" | "dark"))
        .unwrap_or_else(|| "system".to_string());
    let backdrop = registry::read_hkcu_string(H_SUPER_KEY, "App.Backdrop")
        .filter(|b| matches!(b.as_str(), "acrylic" | "mica" | "none"))
        .unwrap_or_else(|| "acrylic".to_string());
    let effective_dark = resolved_dark(&theme);
    (theme, backdrop, effective_dark)
}

pub fn read_tray_menu_style() -> String {
    // Always use H-Super's native WinUI 3 NotifyIcon MenuFlyout so Explorer keeps the process alive
    // without spawning any hidden Win32 KeepAlive host window.
    "large".to_string()
}

pub fn write_tray_menu_style(style: &str) -> Result<String, String> {
    let _ = match style {
        "large" | "standard" => style,
        _ => return Err(format!("Unsupported tray menu style: {style}")),
    };
    registry::write_hkcu_string(H_SUPER_KEY, "App.TrayMenuStyle", Some("large"))?;
    Ok("large".to_string())
}

pub fn write_appearance(theme: &str, backdrop: &str) -> Result<(String, String, bool), String> {
    let t = match theme {
        "light" | "dark" | "system" => theme,
        _ => return Err(format!("Unsupported theme: {theme}")),
    };
    let b = match backdrop {
        "acrylic" | "mica" | "none" => backdrop,
        _ => return Err(format!("Unsupported backdrop: {backdrop}")),
    };
    registry::write_hkcu_string(H_SUPER_KEY, "App.Theme", Some(t))?;
    registry::write_hkcu_string(H_SUPER_KEY, "App.Backdrop", Some(b))?;
    Ok((t.to_string(), b.to_string(), resolved_dark(t)))
}

fn cached_battery_health() -> Option<win32::BatteryHealth> {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    static CACHE: OnceLock<Mutex<(Option<win32::BatteryHealth>, Option<Instant>)>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new((None, None)));
    let mut guard = lock.lock().unwrap();
    if guard.1.is_none_or(|at| at.elapsed() >= Duration::from_secs(600)) {
        guard.0 = win32::read_battery_health();
        guard.1 = Some(Instant::now());
    }
    guard.0.clone()
}

fn battery_watts_for(include_sensors: bool) -> Option<f64> {
    use std::sync::{Mutex, OnceLock};
    static LAST: OnceLock<Mutex<Option<f64>>> = OnceLock::new();
    let lock = LAST.get_or_init(|| Mutex::new(None));
    if include_sensors {
        let val = wmi::query_battery_watts();
        *lock.lock().unwrap() = val;
        val
    } else {
        *lock.lock().unwrap()
    }
}

fn sensors_for(include_sensors: bool) -> sensors::SensorSnapshot {
    use std::sync::{Mutex, OnceLock};
    static LAST: OnceLock<Mutex<Option<sensors::SensorSnapshot>>> = OnceLock::new();
    let lock = LAST.get_or_init(|| Mutex::new(None));
    if include_sensors {
        let s = sensors::read_all();
        *lock.lock().unwrap() = Some(s.clone());
        s
    } else if let Some(mut cached) = lock.lock().unwrap().clone() {
        cached.cpu_load_pct = win32::read_cpu_load_percent().or(cached.cpu_load_pct);
        let dgpu_state = win32::read_dgpu_power_state();
        cached.dgpu_power_state = dgpu_state.as_str().to_string();
        if matches!(
            dgpu_state,
            win32::DgpuPowerState::Sleeping | win32::DgpuPowerState::NotPresent
        ) {
            crate::hardware::gpu_load::release_gpu_pdh();
            cached.gpu_temp_c = None;
            cached.gpu_load_pct = None;
            cached.gpu_power_w = None;
            cached.gpu_clock_mhz = None;
        } else {
            let mut nvml_tel = win32::read_nvidia_gpu_telemetry();
            if nvml_tel.temp_c.is_none() {
                nvml_tel.temp_c = specs::read_gpu_temp();
            }
            let pdh_dgpu = if nvml_tel.util_pct.is_none() {
                crate::hardware::gpu_load::sample_gpu_load_pct()
            } else {
                None
            };
            let (load, temp, pwr, clk) =
                sensors::resolve_dgpu_telemetry(dgpu_state, pdh_dgpu, &nvml_tel);
            cached.gpu_load_pct = load;
            cached.gpu_temp_c = temp.or(cached.gpu_temp_c);
            cached.gpu_power_w = pwr.or(cached.gpu_power_w);
            cached.gpu_clock_mhz = clk.or(cached.gpu_clock_mhz);
        }
        if let Some((p, u, tot)) = win32::read_ram_stats() {
            cached.mem_load_pct = Some(p);
            cached.mem_used_gb = u;
            cached.mem_total_gb = tot;
        }
        cached
    } else {
        let dgpu_state = win32::read_dgpu_power_state();
        let dgpu_power_state = dgpu_state.as_str().to_string();
        let (gpu_load_pct, gpu_temp_c, gpu_power_w, gpu_clock_mhz) = if matches!(
            dgpu_state,
            win32::DgpuPowerState::Sleeping | win32::DgpuPowerState::NotPresent
        ) {
            crate::hardware::gpu_load::release_gpu_pdh();
            (None, None, None, None)
        } else {
            let mut nvml_tel = win32::read_nvidia_gpu_telemetry();
            if nvml_tel.temp_c.is_none() {
                nvml_tel.temp_c = specs::read_gpu_temp();
            }
            let pdh_dgpu = if nvml_tel.util_pct.is_none() {
                crate::hardware::gpu_load::sample_gpu_load_pct()
            } else {
                None
            };
            sensors::resolve_dgpu_telemetry(dgpu_state, pdh_dgpu, &nvml_tel)
        };
        let (mem_load_pct, mem_used_gb, mem_total_gb) = match win32::read_ram_stats() {
            Some((p, u, tot)) => (Some(p), u, tot),
            None => (None, 0.0, 0.0),
        };
        sensors::SensorSnapshot {
            elevated: win32::is_elevated(),
            cpu_load_pct: win32::read_cpu_load_percent(),
            gpu_temp_c,
            gpu_load_pct,
            gpu_power_w,
            gpu_clock_mhz,
            dgpu_power_state,
            mem_load_pct,
            mem_used_gb,
            mem_total_gb,
            ..Default::default()
        }
    }
}

pub fn collect_snapshot(include_sensors: bool) -> AppSnapshot {
    let sensor_data = sensors_for(include_sensors);

    let (theme, backdrop, effective_dark) = read_appearance();
    let language = registry::read_hkcu_string(H_SUPER_KEY, "App.Language")
        .unwrap_or_else(|| "Auto".to_string());
    let (lid_keep_ac, lid_keep_dc) = win32::get_lid_keep_running();
    let (charge_turbo_supported, charge_turbo_enabled) =
        crate::features::charge_limit::read_charge_turbo();
    let (lid_power_on_supported, lid_power_on_enabled) = devices::read_lid_power_on();

    AppSnapshot {
        specs: specs::read_specs(),
        power: win32::get_power_state(),
        battery_watts: battery_watts_for(include_sensors),
        battery_health: cached_battery_health(),
        sensors: sensor_data,
        charge: ChargeState {
            current: registry::read_hkcu_string(H_SUPER_KEY, "Charge.Current"),
            chosen: registry::read_hkcu_string(H_SUPER_KEY, "Charge.Chosen"),
            once: registry::read_hkcu_flag(H_SUPER_KEY, "Charge.Once").unwrap_or(false),
            custom_start: crate::features::charge_limit::saved_custom_range().0,
            custom_end: crate::features::charge_limit::saved_custom_range().1,
            turbo_supported: charge_turbo_supported,
            turbo_enabled: charge_turbo_enabled,
        },
        keyboard: KeyboardState {
            supported: keyboard_light::is_supported(),
            current: registry::read_hkcu_string(H_SUPER_KEY, "Light.Current"),
            chosen: registry::read_hkcu_string(H_SUPER_KEY, "Light.Chosen"),
            auto_supported: registry::read_hkcu_flag(H_SUPER_KEY, "Light.AutoSupported")
                .unwrap_or(true),
            idle_seconds: keyboard_light::get_idle_timeout(),
            schedule_enabled: crate::features::schedule::is_enabled(),
            schedule_paused: crate::features::schedule::is_paused(),
            schedule_start_hour: crate::features::schedule::start_hour(),
            schedule_end_hour: crate::features::schedule::end_hour(),
            schedule_level: crate::features::schedule::level(),
            theme_enabled: keyboard_light::is_theme_enabled(),
            theme_paused: keyboard_light::is_theme_paused(),
            theme_light_level: keyboard_light::theme_light_level(),
            theme_dark_level: keyboard_light::theme_dark_level(),
            system_dark_mode: win32::is_system_dark_mode(),
            off_on_lock: keyboard_light::is_off_on_lock(),
            off_on_low_battery: keyboard_light::is_off_on_low_battery(),
        },
        hotkeys: HotkeysState {
            fn_mode: registry::read_hkcu_string(H_SUPER_KEY, "Keys.FnMode"),
            f10_action: registry::read_hkcu_string(H_SUPER_KEY, "Keys.F10")
                .unwrap_or_else(|| "MagicDeck".to_string()),
            f10_command: registry::read_hkcu_string(H_SUPER_KEY, "Keys.F10Command"),
            f11_action: registry::read_hkcu_string(H_SUPER_KEY, "Keys.F11")
                .unwrap_or_else(|| "WinClipboard".to_string()),
            f11_command: registry::read_hkcu_string(H_SUPER_KEY, "Keys.F11Command"),
            f12_action: registry::read_hkcu_string(H_SUPER_KEY, "Keys.F12")
                .unwrap_or_else(|| "Snipping".to_string()),
            f12_command: registry::read_hkcu_string(H_SUPER_KEY, "Keys.F12Command"),
            f11_f12_supported: crate::features::hotkeys::f11_f12_supported(),
        },
        touchpad: TouchpadState {
            present: touchpad::is_present(),
            vibration: registry::read_hkcu_string(H_SUPER_KEY, "Touchpad.Vibration"),
            press_sensitivity: registry::read_hkcu_string(
                H_SUPER_KEY,
                "Touchpad.PressSensitivity",
            ),
            brightness_edge: registry::read_hkcu_flag(
                H_SUPER_KEY,
                "Touchpad.Edge.Brightness",
            )
            .unwrap_or(true),
            volume_edge: registry::read_hkcu_flag(H_SUPER_KEY, "Touchpad.Edge.Volume")
                .unwrap_or(true),
            knuckle_screenshot: registry::read_hkcu_flag(
                H_SUPER_KEY,
                "Touchpad.KnuckleScreenshot",
            )
            .unwrap_or(false),
        },
        display: display::read_state(),
        sound: SoundState {
            spatial_supported: devices::is_spatial_audio_supported(),
            spatial_audio: devices::is_spatial_audio(),
        },
        camera_off: devices::is_camera_off(),
        mic_muted: devices::is_mic_muted(),
        touchscreen_supported: devices::is_touchscreen_supported(),
        touchscreen_off: devices::is_touchscreen_disabled().unwrap_or(false),
        touchpad_enabled: devices::is_touchpad_enabled(),
        touchpad_disable_with_mouse: devices::is_touchpad_disable_with_mouse(),
        wifi_enabled: devices::is_wifi_enabled(),
        vbs_enabled: devices::is_vbs_enabled(),
        osd_enabled: crate::ui::osd_window::is_osd_enabled(),
        bios_wmi_available: crate::hardware::bios::is_wmi_present(),
        lid_keep_ac,
        lid_keep_dc,
        lid_power_on_supported,
        lid_power_on_enabled,
        power_unlock_enabled: devices::is_power_unlock_enabled(),
        performance: {
            if !include_sensors && win32::is_elevated() {
                let _ = performance_mode::sync_from_bios();
            }
            PerformanceState {
                honor_supported: registry::read_hkcu_flag(H_SUPER_KEY, "Performance.Supported")
                    .unwrap_or(true),
                hunter_supported: performance_mode::is_hunter_supported(),
                honor_mode: performance_mode::current_stored_state().to_string(),
                ac_preferred_mode: performance_mode::preferred_ac_mode(),
                restore_on_ac: performance_mode::should_restore_on_ac(),
                hunter_gear: performance_mode::current_hunter_gear(),
                windows_mode: win32::get_power_overlay_mode().map(|s| s.to_string()),
            }
        },
        power_tuning: crate::features::power_tuning::read_state(),
        app_profiles: crate::features::app_profiles::read_state(),
        pc_manager_compat: crate::features::pc_manager_compat::read_state(),
        keep_awake: keep_awake::snapshot(),
        gpu_mux: devices::read_gpu_mux_status(),
        cooling: crate::features::cooling::read_state(),
        gpu_oc: crate::features::gpu_oc::read_state(),
        app: AppPreferences {
            elevated: win32::is_elevated(),
            autostart: autostart::is_enabled(),
            language,
            theme,
            effective_dark,
            backdrop,
            tray_menu_style: read_tray_menu_style(),
            ram_trim_tier: crate::features::memory_trim::saved_tier(),
            installed: crate::maintenance::installer::is_installed(),
            is_installed_copy: crate::maintenance::installer::is_installed_copy(),
            update_check: registry::read_hkcu_flag(H_SUPER_KEY, "App.UpdateCheck")
                .unwrap_or(true),
            version: crate::maintenance::version::SEMVER.to_string(),
            version_display: crate::maintenance::version::display_version(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_appearance_and_tray_menu_styles() {
        assert!(write_tray_menu_style("huge").is_err());
        assert!(write_tray_menu_style("").is_err());
        assert!(write_appearance("sepia", "mica").is_err());
        assert!(write_appearance("dark", "glass").is_err());
    }
}
