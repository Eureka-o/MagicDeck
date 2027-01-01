use crate::features::{devices, display, performance_mode};
use crate::i18n::{t, tf};
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::{win32, wmi};
use crate::ui::osd_window::{self, PopupIcon};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const PRESS_MIC: u32 = 0x287;
const PRESS_CAMERA: u32 = 0x288;
const PRESS_WIFI: u32 = 0x289; // 649 (F9ID in Huawei OSD_Daemon)
const PRESS_F10: u32 = 0x28A;
const PRESS_F11: u32 = 0x28B;
const WIN_KEY_ON: u32 = 0x28C; // 652 (F3ID_EN / IDS_OSD_WIN_KEY_ON)
const WIN_KEY_OFF: u32 = 0x28D; // 653 (F3ID_NO / IDS_OSD_WIN_KEY_OFF)
const PRESS_SNIP: u32 = 0x28E;

const PD_ERROR: u32 = 0x293; // 659 (wrong USB-C port for charging)
const VIDEO_OUT_ERROR: u32 = 0x294; // 660 (USB-C port without video output)
const UNSTANDARD_CHARGER: u32 = 0x296; // 662 (low-wattage / non-standard charger)
const PD_ERROR_TBT: u32 = 0x2C2; // 706 (Thunderbolt PD port error)

const TOUCHPAD_ON: u32 = 0x283;
const TOUCHPAD_OFF: u32 = 0x2A3;

const LIGHT_OFF: u32 = 0x2B1;
const LIGHT_DIM: u32 = 0x2B2;
const LIGHT_BRIGHT: u32 = 0x2B3;
const LIGHT_AUTO: u32 = 0x2B4;

const CAMERA_REMOVED: u32 = 0x2E0;
const CAMERA_ATTACHED: u32 = 0x2E1;
const HUAWEI_CAMERA_ON: u32 = 0x2BC; // 700 (CAMERA_ID_ON in Huawei OSD_Daemon)
const HUAWEI_CAMERA_OFF: u32 = 0x2BD; // 701 (CAMERA_ID_OFF in Huawei OSD_Daemon)

const PERF_OFF: u32 = 0x2A0;
const PERF_ON: u32 = 0x2A1;
const PERF_SWITCH_UNSTANDARD: u32 = 0x2A5; // 677 (PERF_ID_SWITCH_UNSTANDRAD)
const PERF_SWITCH_FAILED: u32 = 0x2A6; // 678 (PERF_ID_SWITCH_FALED)
const PERF_HUNTER: u32 = 0x2A8;

const REFRESH_TOGGLE: u32 = 0x2A7; // 679 (REFRESH_RATE in HONOR OSD_Daemon)
const HUAWEI_REFRESH_TOGGLE: u32 = 0x2C0; // 704 (REFR_ID_RATE_CHANGE in Huawei OSD_Daemon)

static DEBOUNCE: OnceLock<Mutex<std::collections::HashMap<u32, Instant>>> = OnceLock::new();
static OPEN_MAIN: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
static STATE_CHANGED: OnceLock<std::sync::Arc<dyn Fn() + Send + Sync>> = OnceLock::new();
static BIOS_WATCHER: Mutex<Option<wmi::OemWmiWatcher>> = Mutex::new(None);

fn should_handle(code: u32, min_ms: u64) -> bool {
    let map = DEBOUNCE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let Ok(mut guard) = map.lock() else {
        return true;
    };
    let now = Instant::now();
    if let Some(prev) = guard.get(&code) {
        if now.duration_since(*prev) < Duration::from_millis(min_ms) {
            return false;
        }
    }
    guard.insert(code, now);
    true
}

/// Returns true for legacy Huawei/HONOR laptop models where F11/F12 are hardware PrtScr/Ins keys
/// rather than programmable WMI hotkey events (`0x28B` / `0x28E`).
pub fn is_legacy_f11_f12_model(product_name: &str) -> bool {
    let up = product_name.trim().to_ascii_uppercase();
    const PREFIXES: &[&str] = &[
        "HBB-", "KPL-", "MACH-", "NBL-", "BOH-", "BOD-", "BBR-", "HLY-", "HLYL-", "LYL-", "HYM-",
        "MRC-", "WT-W", "WRT-", "WRTB-", "KLVC-", "KLVL-",
    ];
    PREFIXES.iter().any(|p| up.starts_with(p))
}

/// Returns whether F11 and F12 emit programmable BIOS WMI events on this laptop.
/// Auto-unlocks if a live `0x28B`/`0x28E` event is ever observed.
pub fn f11_f12_supported() -> bool {
    if registry::read_hkcu_flag(H_SUPER_KEY, "Keys.F11F12Seen").unwrap_or(false) {
        return true;
    }
    let product =
        registry::read_hklm_string(r"HARDWARE\DESCRIPTION\System\BIOS", "SystemProductName")
            .unwrap_or_default();
    !is_legacy_f11_f12_model(&product)
}

pub fn register_open_main<F: Fn() + Send + Sync + 'static>(f: F) {
    let _ = OPEN_MAIN.set(Box::new(f));
}

pub fn show_perf_osd(mode: &str) {
    match mode {
        "Performance" => osd_window::post_popup_sized(
            PopupIcon::PowerPerformance,
            t("Power mode"),
            Some(t("Performance§honor")),
            None,
            Some(300.0),
        ),
        "Hunter" => {
            let gear = performance_mode::current_hunter_gear();
            let gear_s = gear.to_string();
            let title = format!(
                "{} {} 档 · {}",
                t("Hunter"),
                gear_s,
                performance_mode::hunter_gear_label(gear)
            );
            osd_window::post_popup_dots(
                PopupIcon::PowerHunter,
                title,
                None,
                (gear, 5),
                Some(316.0),
            );
        }
        _ => osd_window::post_popup_sized(
            PopupIcon::PowerBalanced,
            t("Power mode"),
            Some(t("Balanced§honor")),
            None,
            Some(300.0),
        ),
    }
}

fn show_perf_fail_osd() {
    osd_window::post_popup_sized(
        PopupIcon::PowerFail,
        t("Power mode"),
        Some(t("Switch failed")),
        None,
        Some(300.0),
    );
}

pub fn should_listen_bios_keys() -> bool {
    crate::features::pc_manager_compat::read_mode() != "yield"
}

pub fn stop_bios_key_listener(wait_timeout: Option<Duration>) {
    let watcher = BIOS_WATCHER.lock().ok().and_then(|mut g| g.take());
    if let Some(w) = watcher {
        if let Some(timeout) = wait_timeout {
            w.stop_and_wait(timeout);
        } else {
            w.request_stop();
        }
    }
}

pub fn sync_bios_key_listener() {
    if !should_listen_bios_keys() {
        stop_bios_key_listener(None);
        return;
    }
    let Some(cb) = STATE_CHANGED.get().cloned() else {
        return;
    };
    let mut guard = match BIOS_WATCHER.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard.is_some() {
        return;
    }
    *guard = Some(spawn_bios_key_listener(cb));
}

pub fn start_bios_key_listener<F>(on_state_change: F)
where
    F: Fn() + Send + Sync + 'static,
{
    let cb = std::sync::Arc::new(on_state_change);
    let _ = STATE_CHANGED.set(cb.clone());
    if !should_listen_bios_keys() {
        stop_bios_key_listener(None);
        return;
    }
    let mut guard = match BIOS_WATCHER.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard.is_some() {
        return;
    }
    let use_cb = STATE_CHANGED.get().cloned().unwrap_or(cb);
    *guard = Some(spawn_bios_key_listener(use_cb));
}

#[derive(Debug, Eq, PartialEq)]
enum PerfHotkeyRoute {
    IgnoreEcho,
    InGame {
        show_osd: bool,
        record_manual_override: bool,
    },
    Normal {
        update_ac_pref: bool,
        show_osd: bool,
    },
}

fn route_perf_hotkey(is_echo: bool, in_game: bool, from_unplug: bool) -> PerfHotkeyRoute {
    if is_echo {
        return PerfHotkeyRoute::IgnoreEcho;
    }
    if in_game {
        PerfHotkeyRoute::InGame {
            show_osd: !from_unplug,
            record_manual_override: !from_unplug,
        }
    } else {
        PerfHotkeyRoute::Normal {
            update_ac_pref: !from_unplug,
            show_osd: !from_unplug,
        }
    }
}

fn handle_perf_hotkey(mode: &str, cb: &dyn Fn()) {
    let is_echo = performance_mode::is_recent_ephemeral_mode_write(mode);
    // If BIOS dropped to Smart because charger was unplugged, preserve AC preference
    // and let the unplug OSD speak without clobbering it.
    let from_unplug = mode == "Smart" && performance_mode::is_recent_unplug_or_battery();
    let in_game = crate::features::app_profiles::is_game_session_active();
    match route_perf_hotkey(is_echo, in_game, from_unplug) {
        PerfHotkeyRoute::IgnoreEcho => {
            crate::maintenance::logger::info(&format!(
                "Hotkeys: ignored BIOS echo for ephemeral performance mode {mode}"
            ));
        }
        PerfHotkeyRoute::InGame {
            show_osd,
            record_manual_override,
        } => {
            performance_mode::store_state(mode, false);
            if record_manual_override {
                crate::features::app_profiles::notify_manual_override(
                    crate::features::app_profiles::ManualOverrideField::PerformanceMode,
                );
            }
            if show_osd {
                show_perf_osd(mode);
            }
            crate::reactor::notify_ui_refresh_only();
        }
        PerfHotkeyRoute::Normal {
            update_ac_pref,
            show_osd,
        } => {
            performance_mode::store_state(mode, update_ac_pref);
            if mode == "Hunter" && update_ac_pref && win32::is_elevated() {
                win32::spawn_bg(
                    "md-hunter-gear-sync",
                    crate::features::performance_mode::reapply_saved_hunter_gear_if_live,
                );
            }
            if show_osd {
                show_perf_osd(mode);
            }
            cb();
        }
    }
}

fn spawn_bios_key_listener(cb: std::sync::Arc<dyn Fn() + Send + Sync>) -> wmi::OemWmiWatcher {
    wmi::watch_oem_wmi_events(move |code| {
        if !win32::is_active_console_session()
            || crate::features::pc_manager_compat::should_yield_hotkeys()
        {
            return;
        }
        match code {
            PRESS_MIC if should_handle(PRESS_MIC, 80) => {
                if let Ok(muted) = win32::toggle_default_mic_mute() {
                    if muted {
                        osd_window::post_popup(
                            PopupIcon::MicrophoneOff,
                            t("Microphone off"),
                            None,
                            None,
                        );
                    } else {
                        osd_window::post_popup(
                            PopupIcon::Microphone,
                            t("Microphone on"),
                            None,
                            None,
                        );
                    }
                    std::thread::spawn(move || {
                        let _ = devices::set_mic_led(muted);
                    });
                }
                cb();
            }
            PRESS_CAMERA if should_handle(PRESS_CAMERA, 80) => {
                let next = !devices::is_camera_off();
                if crate::hardware::privileged::run_action(
                    "camera-off",
                    if next { "true" } else { "false" },
                    true,
                )
                .is_ok()
                {
                    if next {
                        osd_window::post_popup(PopupIcon::CameraOff, t("Camera off"), None, None);
                    } else {
                        osd_window::post_popup(PopupIcon::Camera, t("Camera on"), None, None);
                    }
                }
                cb();
            }
            PRESS_WIFI if should_handle(PRESS_WIFI, 400) => {
                if let Ok(enabled) = devices::toggle_wifi() {
                    if enabled {
                        osd_window::post_popup(PopupIcon::Wifi, t("Wi-Fi on"), None, None);
                    } else {
                        osd_window::post_popup(PopupIcon::WifiOff, t("Wi-Fi off"), None, None);
                    }
                }
                cb();
            }
            TOUCHPAD_ON => {
                osd_window::post_popup(PopupIcon::Touchpad, t("Touchpad on"), None, None);
                cb();
            }
            TOUCHPAD_OFF => {
                osd_window::post_popup(PopupIcon::TouchpadOff, t("Touchpad off"), None, None);
                cb();
            }
            LIGHT_OFF if should_handle(LIGHT_OFF, 150) => {
                let _ = registry::write_hkcu_string(H_SUPER_KEY, "Light.Current", Some("Off"));
                let _ = registry::write_hkcu_string(H_SUPER_KEY, "Light.Chosen", Some("Off"));
                let _ = registry::write_hkcu_string(H_SUPER_KEY, "Light.Emulated", None);
                crate::features::keyboard_light::note_manual_override();
                osd_window::post_popup(
                    PopupIcon::KeyboardLightOff,
                    t("Keyboard light"),
                    None,
                    Some(0.0),
                );
                cb();
            }
            LIGHT_DIM if should_handle(LIGHT_DIM, 150) => {
                let _ = registry::write_hkcu_string(H_SUPER_KEY, "Light.Current", Some("Dim"));
                let _ = registry::write_hkcu_string(H_SUPER_KEY, "Light.Chosen", Some("Dim"));
                let _ = registry::write_hkcu_string(H_SUPER_KEY, "Light.Emulated", None);
                crate::features::keyboard_light::note_manual_override();
                osd_window::post_popup(
                    PopupIcon::KeyboardLight,
                    t("Keyboard light"),
                    None,
                    Some(0.5),
                );
                cb();
            }
            LIGHT_BRIGHT if should_handle(LIGHT_BRIGHT, 150) => {
                let _ = registry::write_hkcu_string(H_SUPER_KEY, "Light.Current", Some("Bright"));
                let _ = registry::write_hkcu_string(H_SUPER_KEY, "Light.Chosen", Some("Bright"));
                let _ = registry::write_hkcu_string(H_SUPER_KEY, "Light.Emulated", None);
                crate::features::keyboard_light::note_manual_override();
                osd_window::post_popup(
                    PopupIcon::KeyboardLight,
                    t("Keyboard light"),
                    None,
                    Some(1.0),
                );
                cb();
            }
            LIGHT_AUTO if should_handle(LIGHT_AUTO, 150) => {
                let _ = registry::write_hkcu_string(H_SUPER_KEY, "Light.Current", Some("Auto"));
                let _ = registry::write_hkcu_string(H_SUPER_KEY, "Light.Chosen", Some("Auto"));
                let _ = registry::write_hkcu_string(H_SUPER_KEY, "Light.Emulated", None);
                crate::features::keyboard_light::note_manual_override();
                osd_window::post_popup(
                    PopupIcon::KeyboardLight,
                    t("Keyboard light"),
                    Some(t("Auto")),
                    None,
                );
                cb();
            }
            CAMERA_REMOVED | HUAWEI_CAMERA_OFF if should_handle(CAMERA_REMOVED, 400) => {
                osd_window::post_popup(PopupIcon::CameraOff, t("Camera off"), None, None);
                cb();
            }
            CAMERA_ATTACHED | HUAWEI_CAMERA_ON if should_handle(CAMERA_ATTACHED, 400) => {
                osd_window::post_popup(PopupIcon::Camera, t("Camera on"), None, None);
                cb();
            }
            PRESS_F10 if should_handle(PRESS_F10, 350) => {
                let act = registry::read_hkcu_string(H_SUPER_KEY, "Keys.F10")
                    .unwrap_or_else(|| "MagicDeck".into());
                let cmd = registry::read_hkcu_string(H_SUPER_KEY, "Keys.F10Command");
                run_binding(&act, cmd.as_deref());
            }
            PRESS_F11 if should_handle(PRESS_F11, 350) => {
                let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Keys.F11F12Seen", Some(true));
                let act = registry::read_hkcu_string(H_SUPER_KEY, "Keys.F11")
                    .unwrap_or_else(|| "WinClipboard".into());
                let cmd = registry::read_hkcu_string(H_SUPER_KEY, "Keys.F11Command");
                run_binding(&act, cmd.as_deref());
            }
            PRESS_SNIP if should_handle(PRESS_SNIP, 350) => {
                let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Keys.F11F12Seen", Some(true));
                let act = registry::read_hkcu_string(H_SUPER_KEY, "Keys.F12")
                    .unwrap_or_else(|| "Snipping".into());
                let cmd = registry::read_hkcu_string(H_SUPER_KEY, "Keys.F12Command");
                run_binding(&act, cmd.as_deref());
            }
            PERF_OFF if should_handle(PERF_OFF, 120) => {
                handle_perf_hotkey("Smart", cb.as_ref());
            }
            PERF_ON if should_handle(PERF_ON, 120) => {
                handle_perf_hotkey("Performance", cb.as_ref());
            }
            PERF_HUNTER if should_handle(PERF_HUNTER, 120) => {
                handle_perf_hotkey("Hunter", cb.as_ref());
            }
            PERF_SWITCH_FAILED | PERF_SWITCH_UNSTANDARD
                if should_handle(PERF_SWITCH_FAILED, 250) =>
            {
                let _ = performance_mode::sync_from_bios();
                show_perf_fail_osd();
                cb();
            }
            REFRESH_TOGGLE | HUAWEI_REFRESH_TOGGLE if should_handle(REFRESH_TOGGLE, 250) => {
                if crate::features::app_profiles::is_game_session_active() {
                    if let Some(hz) = win32::get_built_in_display_info()
                        .and_then(|info| {
                            display::next_refresh_rate(&info.available_hz, info.current_hz)
                        })
                        .filter(|&next| display::set_refresh_rate_ephemeral(next).is_ok())
                    {
                        crate::features::app_profiles::notify_manual_override(
                            crate::features::app_profiles::ManualOverrideField::RefreshRate,
                        );
                        let hzs = hz.to_string();
                        osd_window::post_popup_sized(
                            PopupIcon::RefreshRate,
                            t("Refresh rate"),
                            Some(tf("{0} Hz", &[&hzs])),
                            None,
                            Some(280.0),
                        );
                    }
                    crate::reactor::notify_ui_refresh_only();
                } else {
                    if let Ok(hz) = display::cycle_refresh_rate() {
                        let hzs = hz.to_string();
                        osd_window::post_popup_sized(
                            PopupIcon::RefreshRate,
                            t("Refresh rate"),
                            Some(tf("{0} Hz", &[&hzs])),
                            None,
                            Some(280.0),
                        );
                    }
                    cb();
                }
            }
            WIN_KEY_ON if should_handle(WIN_KEY_ON, 250) => {
                osd_window::post_popup(PopupIcon::Info, t("Win key enabled"), None, None);
            }
            WIN_KEY_OFF if should_handle(WIN_KEY_OFF, 250) => {
                osd_window::post_popup(PopupIcon::Info, t("Win key locked"), None, None);
            }
            PD_ERROR | PD_ERROR_TBT if should_handle(PD_ERROR, 2000) => {
                osd_window::post_popup(
                    PopupIcon::Warning,
                    t("Use the charging USB-C port"),
                    None,
                    None,
                );
            }
            VIDEO_OUT_ERROR if should_handle(VIDEO_OUT_ERROR, 2000) => {
                osd_window::post_popup(
                    PopupIcon::Warning,
                    t("This USB-C port does not support video"),
                    None,
                    None,
                );
            }
            UNSTANDARD_CHARGER if should_handle(UNSTANDARD_CHARGER, 2000) => {
                osd_window::post_popup(
                    PopupIcon::Warning,
                    t("Low-power charger connected"),
                    None,
                    None,
                );
            }
            other => {
                static SEEN_UNKNOWN: OnceLock<Mutex<std::collections::HashSet<u32>>> =
                    OnceLock::new();
                let set = SEEN_UNKNOWN.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
                if set.lock().is_ok_and(|mut g| g.insert(other)) {
                    crate::maintenance::logger::info(&format!(
                        "Unhandled OemWMIEvent code: 0x{other:X} ({other})"
                    ));
                }
            }
        }
    })
}

pub fn set_hotkey(key: &str, action: &str, custom_cmd: Option<&str>) -> Result<(), String> {
    let (action_key, cmd_key) = match key.to_ascii_uppercase().as_str() {
        "F10" => ("Keys.F10", "Keys.F10Command"),
        "F11" => ("Keys.F11", "Keys.F11Command"),
        "F12" => ("Keys.F12", "Keys.F12Command"),
        _ => return Err(format!("Unsupported hotkey: {key}")),
    };
    registry::write_hkcu_string(H_SUPER_KEY, action_key, Some(action))?;
    registry::write_hkcu_string(
        H_SUPER_KEY,
        cmd_key,
        custom_cmd.filter(|s| !s.trim().is_empty()),
    )?;
    Ok(())
}

fn resolve_action_target<'a>(action: &str, custom_command: Option<&'a str>) -> Option<&'a str> {
    match action.to_ascii_lowercase().as_str() {
        "calculator" => Some("calculator:"),
        "taskmanager" => Some("taskmgr.exe"),
        "snipping" => Some("ms-screenclip:"),
        "settings" => Some("ms-settings:"),
        "explorer" => Some("explorer.exe"),
        "custom" => custom_command.map(str::trim).filter(|s| !s.is_empty()),
        _ => None,
    }
}

pub fn run_binding(action: &str, custom_command: Option<&str>) {
    if action.eq_ignore_ascii_case("blackcurtain") {
        display::toggle_black_curtain();
        return;
    }
    if action.eq_ignore_ascii_case("externalonly") {
        let next = !display::is_external_only_active();
        let _ = display::set_external_only(next);
        return;
    }
    if action.eq_ignore_ascii_case("clipboardsidebar")
        || action.eq_ignore_ascii_case("winclipboard")
    {
        let _ = win32::trigger_win_v();
        return;
    }
    if action.eq_ignore_ascii_case("memorytrim") {
        std::thread::spawn(|| {
            let tier = crate::features::memory_trim::saved_tier();
            let report = crate::features::memory_trim::optimize_memory(tier, win32::is_elevated());
            crate::features::memory_trim::post_trim_osd(&report);
            if let Some(cb) = STATE_CHANGED.get() {
                cb();
            }
        });
        return;
    }
    if action.eq_ignore_ascii_case("gpucycle") {
        std::thread::spawn(|| {
            let cur = crate::features::gpu_mux::saved_mode();
            let next = match cur.as_str() {
                "Smart" => "Integrated",
                "Integrated" => "Hybrid",
                _ => "Smart",
            };
            match crate::features::gpu_mux::apply_mode(next) {
                Ok(_) => {
                    let cn = match next {
                        "Smart" => "智能切换",
                        "Integrated" => "仅核显",
                        "Hybrid" => "双显卡",
                        _ => next,
                    };
                    osd_window::post_popup_sized(
                        PopupIcon::RefreshRate,
                        "显卡模式",
                        Some(cn.into()),
                        None,
                        Some(280.0),
                    );
                }
                Err(e) => {
                    osd_window::post_popup(PopupIcon::Warning, "显卡切换受阻", Some(e), None);
                }
            }
            if let Some(cb) = STATE_CHANGED.get() {
                cb();
            }
        });
        return;
    }
    if action.eq_ignore_ascii_case("quickflyout")
        || action.eq_ignore_ascii_case("magicdeck")
        || action.eq_ignore_ascii_case("hsuper")
        || action.eq_ignore_ascii_case("honorsuper")
    {
        if let Some(cb) = OPEN_MAIN.get() {
            cb();
        }
        return;
    }
    if let Some(t) = resolve_action_target(action, custom_command) {
        let _ = win32::open_shell_target(t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_legacy_hardware_f11_f12_models() {
        assert!(is_legacy_f11_f12_model("HBB-WX9"));
        assert!(is_legacy_f11_f12_model("hbb-wx9"));
        assert!(is_legacy_f11_f12_model("KPL-W0X"));
        assert!(is_legacy_f11_f12_model("MACH-WX9"));
        assert!(is_legacy_f11_f12_model("MRC-WX0"));
        assert!(!is_legacy_f11_f12_model("DRB-P"));
        assert!(!is_legacy_f11_f12_model("BRN-H"));
        assert!(!is_legacy_f11_f12_model(""));
    }

    #[test]
    fn resolves_hotkey_action_targets_and_rejects_blank_custom() {
        assert_eq!(
            resolve_action_target("calculator", None),
            Some("calculator:")
        );
        assert_eq!(
            resolve_action_target("TaskManager", None),
            Some("taskmgr.exe")
        );
        assert_eq!(
            resolve_action_target("snipping", None),
            Some("ms-screenclip:")
        );
        assert_eq!(
            resolve_action_target("settings", None),
            Some("ms-settings:")
        );
        assert_eq!(
            resolve_action_target("explorer", None),
            Some("explorer.exe")
        );
        assert_eq!(
            resolve_action_target("custom", Some("  notepad.exe  ")),
            Some("notepad.exe")
        );
        assert_eq!(resolve_action_target("custom", Some("   ")), None);
        assert_eq!(resolve_action_target("unknown", None), None);
    }

    #[test]
    fn wmi_event_codes_are_unique_and_match_oem_spec() {
        let codes = [
            PRESS_MIC,
            PRESS_CAMERA,
            PRESS_WIFI,
            PRESS_F10,
            PRESS_F11,
            WIN_KEY_ON,
            WIN_KEY_OFF,
            PRESS_SNIP,
            PD_ERROR,
            VIDEO_OUT_ERROR,
            UNSTANDARD_CHARGER,
            PD_ERROR_TBT,
            TOUCHPAD_ON,
            TOUCHPAD_OFF,
            LIGHT_OFF,
            LIGHT_DIM,
            LIGHT_BRIGHT,
            LIGHT_AUTO,
            CAMERA_REMOVED,
            CAMERA_ATTACHED,
            HUAWEI_CAMERA_ON,
            HUAWEI_CAMERA_OFF,
            PERF_OFF,
            PERF_ON,
            PERF_SWITCH_UNSTANDARD,
            PERF_SWITCH_FAILED,
            PERF_HUNTER,
            REFRESH_TOGGLE,
            HUAWEI_REFRESH_TOGGLE,
        ];
        let unique: std::collections::HashSet<u32> = codes.iter().copied().collect();
        assert_eq!(
            unique.len(),
            codes.len(),
            "Duplicate WMI event code detected"
        );
        assert_eq!(PRESS_WIFI, 0x289);
        assert_eq!(PERF_SWITCH_FAILED, 0x2A6);
        assert_eq!(HUAWEI_REFRESH_TOGGLE, 0x2C0);
    }

    #[test]
    fn routes_perf_hotkeys_for_echo_ingame_and_desktop() {
        assert_eq!(
            route_perf_hotkey(true, false, false),
            PerfHotkeyRoute::IgnoreEcho
        );
        assert_eq!(
            route_perf_hotkey(true, true, true),
            PerfHotkeyRoute::IgnoreEcho
        );
        assert_eq!(
            route_perf_hotkey(false, true, false),
            PerfHotkeyRoute::InGame {
                show_osd: true,
                record_manual_override: true,
            }
        );
        assert_eq!(
            route_perf_hotkey(false, true, true),
            PerfHotkeyRoute::InGame {
                show_osd: false,
                record_manual_override: false,
            }
        );
        assert_eq!(
            route_perf_hotkey(false, false, false),
            PerfHotkeyRoute::Normal {
                update_ac_pref: true,
                show_osd: true
            }
        );
        assert_eq!(
            route_perf_hotkey(false, false, true),
            PerfHotkeyRoute::Normal {
                update_ac_pref: false,
                show_osd: false
            }
        );
    }
}
