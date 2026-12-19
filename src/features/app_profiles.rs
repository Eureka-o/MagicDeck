use crate::features::{display, performance_mode, power_tuning};
use crate::hardware::privileged;
use crate::maintenance::logger;
use crate::native::registry::{self, H_SUPER_KEY};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppProfileRule {
    pub exe_name: String,
    pub performance_mode: Option<String>,
    pub turbo_mode: Option<String>,
    pub refresh_hz: Option<u32>,
    pub color_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppProfilesState {
    pub enabled: bool,
    pub active_exe: Option<String>,
    pub rules: Vec<AppProfileRule>,
}

#[derive(Debug, Clone, Default)]
struct SavedBaseline {
    performance_mode: Option<String>,
    turbo_mode: Option<String>,
    refresh_hz: Option<u32>,
    color_mode: Option<String>,
}

static WATCHER_STARTED: AtomicBool = AtomicBool::new(false);
static WATCHER_STOP: AtomicBool = AtomicBool::new(false);
static WATCHER_TID: AtomicU32 = AtomicU32::new(0);
static WATCHER_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static ACTIVE_STATE: OnceLock<Mutex<(Option<String>, Option<SavedBaseline>)>> = OnceLock::new();

fn state_lock() -> &'static Mutex<(Option<String>, Option<SavedBaseline>)> {
    ACTIVE_STATE.get_or_init(|| Mutex::new((None, None)))
}

pub fn normalize_exe_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"');
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
    if base.is_empty() {
        return None;
    }
    let lower = base.to_ascii_lowercase();
    if lower.ends_with(".exe") {
        Some(lower)
    } else {
        Some(format!("{lower}.exe"))
    }
}

pub fn is_enabled() -> bool {
    registry::read_hkcu_flag(H_SUPER_KEY, "AppProfiles.Enabled").unwrap_or(false)
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    registry::write_hkcu_flag(H_SUPER_KEY, "AppProfiles.Enabled", Some(enabled))?;
    if enabled {
        if !crate::reactor::is_window_only_mode() {
            start_watcher();
        }
    } else {
        stop_watcher();
        restore_baseline_if_active();
    }
    Ok(())
}

pub fn list_rules() -> Vec<AppProfileRule> {
    registry::read_hkcu_string(H_SUPER_KEY, "AppProfiles.Rules")
        .and_then(|json| serde_json::from_str::<Vec<AppProfileRule>>(&json).ok())
        .unwrap_or_default()
}

pub fn save_rules(rules: &[AppProfileRule]) -> Result<(), String> {
    let json = serde_json::to_string(rules).map_err(|e| format!("Serialize rules failed: {e}"))?;
    registry::write_hkcu_string(H_SUPER_KEY, "AppProfiles.Rules", Some(&json))
}

pub fn upsert_rule(mut rule: AppProfileRule) -> Result<(), String> {
    let norm = normalize_exe_name(&rule.exe_name)
        .ok_or_else(|| "Executable name cannot be empty".to_string())?;
    rule.exe_name = norm;
    let mut rules = list_rules();
    if let Some(existing) = rules.iter_mut().find(|r| r.exe_name == rule.exe_name) {
        *existing = rule;
    } else {
        rules.push(rule);
    }
    save_rules(&rules)
}

pub fn remove_rule(exe_name: &str) -> Result<(), String> {
    let Some(norm) = normalize_exe_name(exe_name) else {
        return Ok(());
    };
    let mut rules = list_rules();
    rules.retain(|r| r.exe_name != norm);
    save_rules(&rules)
}

pub fn read_state() -> AppProfilesState {
    let active_exe = state_lock().lock().ok().and_then(|g| g.0.clone());
    AppProfilesState {
        enabled: is_enabled(),
        active_exe,
        rules: list_rules(),
    }
}

pub fn find_matching_rule<'a>(rules: &'a [AppProfileRule], exe: &str) -> Option<&'a AppProfileRule> {
    let lower = exe.to_ascii_lowercase();
    rules.iter().find(|r| r.exe_name.eq_ignore_ascii_case(&lower))
}

fn apply_rule(rule: &AppProfileRule) {
    let mut guard = match state_lock().lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if guard.0.as_deref() == Some(rule.exe_name.as_str()) {
        return;
    }
    if guard.1.is_none() {
        let disp = display::read_state();
        guard.1 = Some(SavedBaseline {
            performance_mode: Some(performance_mode::current_stored_state().to_string()),
            turbo_mode: Some(power_tuning::read_turbo_mode()),
            refresh_hz: disp.info.as_ref().and_then(|i| i.current_hz),
            color_mode: Some(disp.color_mode),
        });
    }
    guard.0 = Some(rule.exe_name.clone());
    drop(guard);

    logger::info(&format!("App profile activated for {}", rule.exe_name));
    if let Some(ref perf) = rule.performance_mode {
        let _ = privileged::run_action("performance-mode-ephemeral", perf, false);
    }
    if let Some(ref turbo) = rule.turbo_mode {
        let _ = power_tuning::set_turbo_mode(turbo);
    }
    if let Some(hz) = rule.refresh_hz {
        let _ = display::set_refresh_rate(hz);
    }
    if let Some(ref color) = rule.color_mode {
        let _ = display::set_color_mode(color);
    }
}

pub fn restore_baseline_if_active() {
    let baseline = {
        let mut guard = match state_lock().lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if guard.0.is_none() {
            return;
        }
        guard.0 = None;
        guard.1.take()
    };

    if let Some(base) = baseline {
        logger::info("App profile deactivated; restoring baseline settings");
        if let Some(ref perf) = base.performance_mode {
            let _ = privileged::run_action("performance-mode-ephemeral", perf, false);
        }
        if let Some(ref turbo) = base.turbo_mode {
            let _ = power_tuning::set_turbo_mode(turbo);
        }
        if let Some(hz) = base.refresh_hz {
            let _ = display::set_refresh_rate(hz);
        }
        if let Some(ref color) = base.color_mode {
            let _ = display::set_color_mode(color);
        }
    }
}

fn foreground_exe_name(hwnd: windows::Win32::Foundation::HWND) -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

    if hwnd.0.is_null() {
        return None;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        normalize_exe_name(&full)
    }
}

fn on_foreground_changed(hwnd: windows::Win32::Foundation::HWND) {
    if !is_enabled() {
        return;
    }
    let Some(exe) = foreground_exe_name(hwnd) else {
        return;
    };
    // Ignore MagicDeck itself so opening settings does not thrash profiles
    if exe.eq_ignore_ascii_case("magicdeck.exe") {
        return;
    }
    let rules = list_rules();
    if let Some(rule) = find_matching_rule(&rules, &exe) {
        apply_rule(rule);
    } else {
        restore_baseline_if_active();
    }
}

/// Stops the foreground window watcher thread cleanly and ensures `UnhookWinEvent` runs.
pub fn stop_watcher() {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

    WATCHER_STOP.store(true, Ordering::SeqCst);
    let tid = WATCHER_TID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
    let handle = WATCHER_THREAD.lock().ok().and_then(|mut g| g.take());
    if let Some(h) = handle {
        let _ = h.join();
    }
    WATCHER_STARTED.store(false, Ordering::SeqCst);
    WATCHER_TID.store(0, Ordering::SeqCst);
}

pub fn sync_watcher() {
    if is_enabled() {
        start_watcher();
    } else {
        stop_watcher();
        restore_baseline_if_active();
    }
}

/// Starts the zero-polling `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` watcher thread.
pub fn start_watcher() {
    if !is_enabled() {
        return;
    }
    if WATCHER_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    WATCHER_STOP.store(false, Ordering::SeqCst);
    let handle = std::thread::Builder::new()
        .name("md-app-profiles".into())
        .spawn(|| {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::System::Threading::GetCurrentThreadId;
            use windows::Win32::UI::Accessibility::{
                SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK,
            };
            use windows::Win32::UI::WindowsAndMessaging::{
                DispatchMessageW, GetMessageW, PeekMessageW, TranslateMessage,
                EVENT_SYSTEM_FOREGROUND, MSG, PM_NOREMOVE, WINEVENT_OUTOFCONTEXT,
                WINEVENT_SKIPOWNPROCESS,
            };

            unsafe extern "system" fn hook_proc(
                _hook: HWINEVENTHOOK,
                event: u32,
                hwnd: HWND,
                _id_object: i32,
                _id_child: i32,
                _event_thread: u32,
                _event_time: u32,
            ) {
                if event == EVENT_SYSTEM_FOREGROUND {
                    on_foreground_changed(hwnd);
                }
            }

            unsafe {
                // Force creation of this thread's message queue before publishing its TID.
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                WATCHER_TID.store(GetCurrentThreadId(), Ordering::SeqCst);

                if WATCHER_STOP.load(Ordering::SeqCst) || !is_enabled() {
                    WATCHER_TID.store(0, Ordering::SeqCst);
                    WATCHER_STARTED.store(false, Ordering::SeqCst);
                    return;
                }

                let hook = SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_FOREGROUND,
                    None,
                    Some(hook_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                );
                if hook.is_invalid() {
                    WATCHER_TID.store(0, Ordering::SeqCst);
                    WATCHER_STARTED.store(false, Ordering::SeqCst);
                    return;
                }
                while !WATCHER_STOP.load(Ordering::SeqCst)
                    && GetMessageW(&mut msg, None, 0, 0).as_bool()
                {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let _ = UnhookWinEvent(hook);
            }
            WATCHER_TID.store(0, Ordering::SeqCst);
            WATCHER_STARTED.store(false, Ordering::SeqCst);
        });
    match handle {
        Ok(h) => {
            if let Ok(mut slot) = WATCHER_THREAD.lock() {
                *slot = Some(h);
            }
        }
        Err(_) => {
            WATCHER_STARTED.store(false, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_matches_app_profile_rules() {
        assert_eq!(
            normalize_exe_name(r#" "C:\Games\Cyberpunk\Cyberpunk2077.exe" "#).as_deref(),
            Some("cyberpunk2077.exe")
        );
        assert_eq!(normalize_exe_name("cs2").as_deref(), Some("cs2.exe"));
        assert_eq!(normalize_exe_name("   "), None);

        let rules = vec![AppProfileRule {
            exe_name: "cs2.exe".into(),
            performance_mode: Some("Hunter".into()),
            turbo_mode: Some("gaming".into()),
            refresh_hz: Some(165),
            color_mode: None,
        }];
        assert!(find_matching_rule(&rules, "CS2.EXE").is_some());
        assert!(find_matching_rule(&rules, "notepad.exe").is_none());
    }
}
