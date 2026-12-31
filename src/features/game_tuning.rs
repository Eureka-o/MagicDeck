//! Reversible, anti-cheat-safe game runtime performance tunings.
//!
//! Every tuner here:
//! - Uses standard Windows APIs only (zero DLL injection, zero unsigned kernel drivers).
//! - Is dormant outside games (zero background threads or hooks when idle).
//! - Saves prior state and restores cleanly on game exit or daemon shutdown.

use crate::features::process_arbiter::{
    collect_performance_cpu_sets, get_process_cpu_sets, nt_query_io_priority, nt_set_io_priority,
    query_process_basename,
};
use crate::features::{keep_awake, memory_trim, process_arbiter};
use crate::maintenance::logger;
use crate::native::win32;
use std::collections::HashSet;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_MORE_DATA, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_NOT_ACTIVE,
    INVALID_HANDLE_VALUE, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, ControlService, EnumServicesStatusExW, OpenSCManagerW, OpenServiceW,
    QueryServiceStatusEx, StartServiceW, ENUM_SERVICE_STATUS_PROCESSW, SC_ENUM_PROCESS_INFO,
    SC_MANAGER_CONNECT, SC_MANAGER_ENUMERATE_SERVICE, SC_STATUS_PROCESS_INFO, SERVICE_CONTROL_STOP,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING, SERVICE_STATE_ALL,
    SERVICE_STATUS, SERVICE_STATUS_PROCESS, SERVICE_STOP, SERVICE_STOPPED, SERVICE_WIN32,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, GetPriorityClass, OpenProcess, ProcessMemoryPriority,
    ProcessPowerThrottling, SetPriorityClass, SetProcessInformation, TerminateProcess,
    ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, IDLE_PRIORITY_CLASS,
    MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_NORMAL, NORMAL_PRIORITY_CLASS,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION,
    PROCESS_TERMINATE,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_LWIN, VK_RWIN};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK,
    KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT,
    WM_SYSKEYDOWN, WM_SYSKEYUP,
};

const TARGET_TIMER_RES_100NS: u32 = 5_000; // 0.5 ms
const FALLBACK_TIMER_RES_100NS: u32 = 10_000; // 1.0 ms

static TIMER_RES_LOCK: Mutex<()> = Mutex::new(());
static TIMER_RES_ACTIVE: AtomicBool = AtomicBool::new(false);
static TIMER_THROTTLE_OPT_OUT: AtomicBool = AtomicBool::new(false);
static TIMER_RES_VALUE: AtomicU32 = AtomicU32::new(0);
static GAME_KEEP_AWAKE_ACTIVE: AtomicBool = AtomicBool::new(false);
static WIN_LOCK_ACTIVE: AtomicBool = AtomicBool::new(false);
static WIN_LOCK_GAME_HWND: AtomicIsize = AtomicIsize::new(0);
static WIN_LOCK_TID: AtomicU32 = AtomicU32::new(0);
static WIN_LOCK_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static ACTIVE_BG_THROTTLES: Mutex<Vec<SavedBgThrottle>> = Mutex::new(Vec::new());
static STANDBY_GUARD_ACTIVE: AtomicBool = AtomicBool::new(false);
static STANDBY_GUARD_GAME_PID: AtomicU32 = AtomicU32::new(0);
static STANDBY_GUARD_LIFECYCLE: Mutex<()> = Mutex::new(());
static STANDBY_GUARD_SIGNAL: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
static STANDBY_GUARD_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static SAVED_TOAST_PREF: Mutex<Option<Option<u32>>> = Mutex::new(None);
static XBOX_CAPTURE_LOCK: Mutex<()> = Mutex::new(());
static XBOX_CAPTURE_GEN: AtomicU64 = AtomicU64::new(0);
static XBOX_ACTIVE_MODE: AtomicU8 = AtomicU8::new(0);
static SAVED_XBOX_BASELINE: Mutex<Option<SavedXboxBaseline>> = Mutex::new(None);

const GAME_CONFIG_STORE_KEY: &str = r"System\GameConfigStore";
const GAME_DVR_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\GameDVR";
const GAME_BAR_KEY: &str = r"Software\Microsoft\GameBar";
const BCAST_DVR_SERVICE_PREFIX: &str = "bcastdvruserservice";
const XBOX_BASELINE_REG_KEY: &str = "GameMode.SavedXboxBaseline";

/// Stale Game Bar host processes recycled only when capture registry keys flip `0 -> 1`.
const XBOX_CAPTURE_RECYCLE_EXES: &[&str] = &["gamebar.exe", "gamebarftserver.exe"];

/// Game Bar capture / overlay processes stopped when leaving a game in on-demand mode.
/// Base Xbox login/auth/store/controller services (`XblAuthManager`, `XblGameSave`,
/// `XboxNetApiSvc`, `XboxGipSvc`, `GamingServices`, `XboxService`) are NEVER touched.
const XBOX_CAPTURE_OVERLAY_EXES: &[&str] = &[
    "gamebar.exe",
    "gamebarftserver.exe",
    "gamebarpresencewriter.exe",
    "xboxgamebarwidgets.exe",
    "xboxgamebar.exe",
    "gamebarelevatedft_alias.exe",
];

/// Optional mode-2 idle tray/helper processes (excludes main `XboxPcApp.exe` and all base services).
const XBOX_COMPANION_TRAY_EXES: &[&str] = &["xboxpctray.exe", "xboxpcappft.exe"];

#[derive(Debug, Clone)]
pub struct SavedProcessBoost {
    pub pid: u32,
    pub created: Option<u64>,
    pub exe_lower: String,
    pub prev_priority: u32,
    pub priority_changed: bool,
    pub throttling_changed: bool,
    pub prev_io_prio: Option<u32>,
    pub prev_cpu_sets: Option<Vec<u32>>,
}

#[derive(Debug, Clone)]
pub struct SavedBgThrottle {
    pub pid: u32,
    pub created: Option<u64>,
    pub exe_name: String,
    pub prev_priority: u32,
    pub priority_changed: bool,
    pub throttling_changed: bool,
    pub prev_mem_prio: Option<u32>,
    pub prev_io_prio: Option<u32>,
    pub prev_cpu_sets: Option<Vec<u32>>,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct SavedXboxBaseline {
    prev_dvr: Option<u32>,
    prev_cap: Option<u32>,
    prev_nexus: Option<u32>,
    prev_historical: Option<u32>,
    prev_bcast_running: bool,
}

fn load_xbox_baseline() -> Option<SavedXboxBaseline> {
    crate::native::registry::read_hkcu_string(
        crate::native::registry::H_SUPER_KEY,
        XBOX_BASELINE_REG_KEY,
    )
    .and_then(|raw| serde_json::from_str::<SavedXboxBaseline>(&raw).ok())
}

fn persist_xbox_baseline(baseline: &SavedXboxBaseline) {
    if let Ok(raw) = serde_json::to_string(baseline) {
        let _ = crate::native::registry::write_hkcu_string(
            crate::native::registry::H_SUPER_KEY,
            XBOX_BASELINE_REG_KEY,
            Some(&raw),
        );
    }
}

fn clear_xbox_baseline() {
    let _ = crate::native::registry::write_hkcu_string(
        crate::native::registry::H_SUPER_KEY,
        XBOX_BASELINE_REG_KEY,
        None,
    );
}

fn query_process_creation_time(h: *mut c_void) -> Option<u64> {
    use windows::Win32::Foundation::{FILETIME, HANDLE};
    use windows::Win32::System::Threading::GetProcessTimes;
    let mut created = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        GetProcessTimes(HANDLE(h), &mut created, &mut exit, &mut kernel, &mut user).ok()?;
    }
    Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

fn process_matches_identity(h: *mut c_void, expected_created: Option<u64>, expected_exe: &str) -> bool {
    let Some(expected) = expected_created else {
        return false;
    };
    if expected_exe.is_empty() {
        return false;
    }
    if query_process_creation_time(h) != Some(expected) {
        return false;
    }
    query_process_basename(h).is_some_and(|cur| cur.eq_ignore_ascii_case(expected_exe))
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeTuningBaseline {
    pub proc_boost: Option<SavedProcessBoost>,
    pub bg_throttled: Vec<SavedBgThrottle>,
    pub bg_throttle_tier: u8,
    pub bg_throttled_count: usize,
    pub timer_raised: bool,
    pub standby_guard_active: bool,
    pub notifications_suppressed: bool,
    pub keep_awake_applied: bool,
    pub win_key_locked: bool,
    /// `0` = unmanaged, `1` = Game Bar & quick screenshot, `2` = capture + idle Xbox tray helpers.
    pub xbox_on_demand_mode: u8,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct XboxCaptureStatus {
    pub capture_reg_enabled: bool,
    pub historical_capture_enabled: bool,
    pub bcast_service_running: bool,
    pub bcast_service_name: Option<String>,
    pub running_capture_procs: usize,
    pub running_tray_procs: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct XboxActionReport {
    pub services_changed: usize,
    pub procs_terminated: usize,
    pub reg_changed: bool,
}

pub fn is_high_res_timer_active() -> bool {
    TIMER_RES_ACTIVE.load(Ordering::SeqCst)
}

/// Raises or releases Windows timer resolution via `NtSetTimerResolution` (`0.5 ms` -> `1.0 ms`).
pub fn set_high_res_timer(enable: bool) -> bool {
    let _guard = TIMER_RES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    type NtSetTimerResolutionFn = unsafe extern "system" fn(u32, u8, *mut u32) -> i32;
    let resolve = || -> Option<NtSetTimerResolutionFn> {
        unsafe {
            let ntdll = GetModuleHandleW(crate::native::sys_util::wide("ntdll.dll").as_ptr());
            if ntdll.is_null() {
                return None;
            }
            let sym = GetProcAddress(ntdll, c"NtSetTimerResolution".as_ptr().cast())?;
            Some(std::mem::transmute(sym))
        }
    };

    let clear_timer_throttle_opt_out = || {
        if TIMER_THROTTLE_OPT_OUT.swap(false, Ordering::SeqCst) {
            let _ = win32::set_timer_resolution_opt_out(false);
        }
    };

    if enable {
        if TIMER_RES_ACTIVE.load(Ordering::SeqCst) {
            return true;
        }
        let Some(nt_set) = resolve() else {
            return false;
        };
        // Opt out of Win11 22H2+ timer-resolution throttling so global 0.5ms/1ms requests apply.
        if win32::set_timer_resolution_opt_out(true) {
            TIMER_THROTTLE_OPT_OUT.store(true, Ordering::SeqCst);
        }
        let mut current = 0u32;
        for req in [TARGET_TIMER_RES_100NS, FALLBACK_TIMER_RES_100NS] {
            let status = unsafe { nt_set(req, 1, &mut current) };
            if status >= 0 {
                TIMER_RES_VALUE.store(req, Ordering::SeqCst);
                TIMER_RES_ACTIVE.store(true, Ordering::SeqCst);
                logger::info(&format!(
                    "Game tuning: high-res timer enabled (requested={}us, current={}us)",
                    req / 10,
                    current / 10
                ));
                return true;
            }
        }
        clear_timer_throttle_opt_out();
        false
    } else {
        if !TIMER_RES_ACTIVE.load(Ordering::SeqCst) {
            clear_timer_throttle_opt_out();
            return false;
        }
        let req = TIMER_RES_VALUE.load(Ordering::SeqCst);
        if req == 0 {
            TIMER_RES_ACTIVE.store(false, Ordering::SeqCst);
            clear_timer_throttle_opt_out();
            return true;
        }
        let Some(nt_set) = resolve() else {
            logger::warn(
                "Game tuning: high-res timer release failed (ntdll symbol missing); will retry",
            );
            return false;
        };
        let mut current = 0u32;
        let status = unsafe { nt_set(req, 0, &mut current) };
        if status >= 0 {
            TIMER_RES_VALUE.store(0, Ordering::SeqCst);
            TIMER_RES_ACTIVE.store(false, Ordering::SeqCst);
            clear_timer_throttle_opt_out();
            logger::info("Game tuning: high-res timer released");
            true
        } else {
            logger::warn(&format!(
                "Game tuning: high-res timer release failed (ntstatus=0x{:08X}); will retry",
                status as u32
            ));
            false
        }
    }
}

/// Raises a game process to `ABOVE_NORMAL_CLASS` (never downgrading `HIGH_CLASS`), disables
/// EcoQoS (`ProcessPowerThrottling`), boosts disk I/O priority when permitted, and optionally
/// soft-pins the game process to P-cores (`SetProcessDefaultCpuSets`) on hybrid CPUs.
/// Silently returns `None` if protected by kernel anti-cheat (`ERROR_ACCESS_DENIED`).
pub fn apply_process_boost(
    pid: u32,
    boost_priority: bool,
    pin_p_cores: bool,
) -> Option<SavedProcessBoost> {
    if pid <= 4 || (!boost_priority && !pin_p_cores) {
        return None;
    }
    let p_core_ids = if pin_p_cores {
        collect_performance_cpu_sets()
    } else {
        Vec::new()
    };
    unsafe {
        let h = OpenProcess(
            PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        );
        if h.is_null() {
            return None;
        }
        let Some(created) = query_process_creation_time(h) else {
            CloseHandle(h);
            return None;
        };
        let Some(exe_lower) = query_process_basename(h) else {
            CloseHandle(h);
            return None;
        };
        let prev_priority = GetPriorityClass(h);
        let mut priority_changed = false;
        let mut throttling_changed = false;
        let mut prev_io_prio = None;

        if boost_priority {
            if matches!(
                prev_priority,
                NORMAL_PRIORITY_CLASS | BELOW_NORMAL_PRIORITY_CLASS | IDLE_PRIORITY_CLASS
            ) && SetPriorityClass(h, ABOVE_NORMAL_PRIORITY_CLASS) != 0
            {
                priority_changed = true;
            }

            let state = PROCESS_POWER_THROTTLING_STATE {
                Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
                StateMask: 0, // Explicitly opt out of EcoQoS throttling.
            };
            throttling_changed = SetProcessInformation(
                h,
                ProcessPowerThrottling,
                (&state as *const PROCESS_POWER_THROTTLING_STATE).cast::<c_void>(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            ) != 0;

            // Ensure normal/high memory priority & attempt IoPriorityHigh (3) when elevated.
            let mem_info = MEMORY_PRIORITY_INFORMATION {
                MemoryPriority: MEMORY_PRIORITY_NORMAL,
            };
            let _ = SetProcessInformation(
                h,
                ProcessMemoryPriority,
                (&mem_info as *const MEMORY_PRIORITY_INFORMATION).cast::<c_void>(),
                size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
            );
            if let Some(prev_io) = nt_query_io_priority(h) {
                if prev_io < 3 && nt_set_io_priority(h, 3) {
                    prev_io_prio = Some(prev_io);
                }
            }
        }

        let prev_cpu_sets = if !p_core_ids.is_empty() {
            use windows::Win32::Foundation::HANDLE;
            use windows::Win32::System::Threading::SetProcessDefaultCpuSets;
            let h_win = HANDLE(h);
            let prev = get_process_cpu_sets(h_win).unwrap_or_default();
            if SetProcessDefaultCpuSets(h_win, Some(&p_core_ids)).as_bool() {
                Some(prev)
            } else {
                None
            }
        } else {
            None
        };

        CloseHandle(h);
        if priority_changed
            || throttling_changed
            || prev_io_prio.is_some()
            || prev_cpu_sets.is_some()
        {
            logger::info(&format!(
                "Game tuning: boosted pid={pid} (priority={priority_changed}, eco_qos_off={throttling_changed}, io_hi={}, p_cores={})",
                prev_io_prio.is_some(),
                if prev_cpu_sets.is_some() { p_core_ids.len() } else { 0 }
            ));
            Some(SavedProcessBoost {
                pid,
                created: Some(created),
                exe_lower,
                prev_priority,
                priority_changed,
                throttling_changed,
                prev_io_prio,
                prev_cpu_sets,
            })
        } else {
            None
        }
    }
}

pub fn restore_process_boost(saved: &SavedProcessBoost) {
    if saved.pid <= 4 {
        return;
    }
    unsafe {
        let h = OpenProcess(
            PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            saved.pid,
        );
        if h.is_null() {
            return;
        }
        if !process_matches_identity(h, saved.created, &saved.exe_lower) {
            CloseHandle(h);
            return;
        }
        if saved.priority_changed && saved.prev_priority != 0 {
            let _ = SetPriorityClass(h, saved.prev_priority);
        }
        if saved.throttling_changed {
            let clear = PROCESS_POWER_THROTTLING_STATE {
                Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: 0,
                StateMask: 0,
            };
            let _ = SetProcessInformation(
                h,
                ProcessPowerThrottling,
                (&clear as *const PROCESS_POWER_THROTTLING_STATE).cast::<c_void>(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            );
        }
        if let Some(prev_io) = saved.prev_io_prio {
            let _ = nt_set_io_priority(h, prev_io);
        }
        if let Some(ref prev_sets) = saved.prev_cpu_sets {
            use windows::Win32::Foundation::HANDLE;
            use windows::Win32::System::Threading::SetProcessDefaultCpuSets;
            let h_win = HANDLE(h);
            if prev_sets.is_empty() {
                let _ = SetProcessDefaultCpuSets(h_win, None);
            } else {
                let _ = SetProcessDefaultCpuSets(h_win, Some(prev_sets));
            }
        }
        CloseHandle(h);
    }
}

/// Temporarily switches Windows power overlay mode on AC to `Performance` (Best Performance),
/// returning the previous overlay mode so game exit restores the user's exact setting.
pub fn apply_ac_perf_plan_ephemeral() -> Option<String> {
    if !win32::get_power_state().plugged_in {
        return None;
    }
    let prev = win32::get_power_overlay_mode().unwrap_or("Balanced");
    if prev.eq_ignore_ascii_case("Performance") {
        return None;
    }
    if win32::set_power_overlay_mode("Performance").is_err() {
        return None;
    }
    logger::info(&format!(
        "Game tuning: switched Windows power overlay {prev} -> Performance"
    ));
    Some(prev.to_string())
}

pub fn restore_ac_perf_plan(prev_mode: &str) {
    if prev_mode.trim().is_empty() {
        return;
    }
    if win32::set_power_overlay_mode(prev_mode).is_ok() {
        logger::info(&format!(
            "Game tuning: restored Windows power overlay {prev_mode}"
        ));
    }
}

// Persistent hardware settings are owned by app_profiles::overrides. Process
// cleanup below must never reset clocks or power modes without a live comparison.

/// Prevents display dim/sleep during controller/wheel gameplay without interfering with the user's
/// standalone Keep-Awake toggle.
pub fn set_game_keep_awake(active: bool) -> bool {
    if active {
        if GAME_KEEP_AWAKE_ACTIVE.swap(true, Ordering::SeqCst) {
            return true;
        }
        keep_awake::set_game_override(true);
        true
    } else {
        if !GAME_KEEP_AWAKE_ACTIVE.swap(false, Ordering::SeqCst) {
            return false;
        }
        keep_awake::set_game_override(false);
        true
    }
}

/// Switches the target game window's IME to English / ASCII mode via `ImmGetDefaultIMEWnd` +
/// `WM_IME_CONTROL(IMC_SETOPENSTATUS=0, IMC_SETCONVERSIONMODE=0)`. Works even when only Chinese
/// Microsoft Pinyin / Sogou / WeType IME is installed, with a strict 150 ms non-blocking timeout.
pub fn switch_game_window_to_english_ime(game_hwnd: isize) -> bool {
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageTimeoutW, SMTO_ABORTIFHUNG};

    if game_hwnd == 0 {
        return false;
    }
    const WM_IME_CONTROL: u32 = 0x0283;
    const IMC_SETCONVERSIONMODE: usize = 0x0002;
    const IMC_SETOPENSTATUS: usize = 0x0006;

    type ImmGetDefaultImeWndFn = unsafe extern "system" fn(*mut c_void) -> *mut c_void;
    unsafe {
        let mut hmod = GetModuleHandleW(crate::native::sys_util::wide("imm32.dll").as_ptr());
        if hmod.is_null() {
            hmod = LoadLibraryW(crate::native::sys_util::wide("imm32.dll").as_ptr());
        }
        if hmod.is_null() {
            return false;
        }
        let Some(sym) = GetProcAddress(hmod, c"ImmGetDefaultIMEWnd".as_ptr().cast()) else {
            return false;
        };
        let get_ime: ImmGetDefaultImeWndFn = std::mem::transmute(sym);
        let ime_hwnd = get_ime(game_hwnd as *mut c_void);
        if ime_hwnd.is_null() {
            return false;
        }
        let mut res1: usize = 0;
        let ok1 = SendMessageTimeoutW(
            ime_hwnd,
            WM_IME_CONTROL,
            IMC_SETOPENSTATUS,
            0,
            SMTO_ABORTIFHUNG,
            150,
            &mut res1,
        ) != 0;
        let mut res2: usize = 0;
        let _ = SendMessageTimeoutW(
            ime_hwnd,
            WM_IME_CONTROL,
            IMC_SETCONVERSIONMODE,
            0,
            SMTO_ABORTIFHUNG,
            150,
            &mut res2,
        );
        if ok1 {
            logger::info(&format!(
                "Game tuning: switched IME to English mode for hwnd=0x{game_hwnd:X}"
            ));
        }
        ok1
    }
}

/// Runs a background memory trim immediately on game entry at the requested tier
/// (`1` = light working-set only, `2` = standard + low-priority standby, `3` = deep),
/// automatically excluding the active game PID and reporting the completed `MemoryTrimReport`.
pub fn spawn_launch_memory_trim<F>(game_pid: u32, tier: u8, on_done: F)
where
    F: FnOnce(memory_trim::MemoryTrimReport) + Send + 'static,
{
    let privileged = win32::is_elevated();
    let eff_tier = if privileged { tier.clamp(1, 3) } else { 1 };
    let _ = std::thread::Builder::new()
        .name("md-game-memtrim".into())
        .spawn(move || {
            let mut excluded = process_arbiter::collect_process_tree_pids_live(game_pid);
            if excluded.is_empty() && game_pid > 4 {
                excluded.push(game_pid);
            }
            let rep = memory_trim::optimize_game_launch_memory(eff_tier, privileged, &excluded);
            logger::info(&format!(
                "Game tuning: launch memory trim tier={eff_tier} reclaimed={:.1} MiB trimmed={} skipped={} note={}",
                rep.reclaimed_mib, rep.trimmed_processes, rep.skipped_processes, rep.note
            ));
            on_done(rep);
        });
}

/// Temporarily silences Windows desktop toast notifications during gameplay to avoid MPO overlay
/// dropouts and focus popups; restores exact previous registry preference on game exit.
pub fn set_suppress_notifications(suppress: bool) -> bool {
    const NOTIF_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Notifications\Settings";
    const TOAST_VAL: &str = "NOC_GLOBAL_SETTING_TOASTS_ENABLED";

    if suppress {
        let mut guard = match SAVED_TOAST_PREF.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        if guard.is_some() {
            return true;
        }
        let prev = crate::native::registry::read_hkcu_dword(NOTIF_KEY, TOAST_VAL);
        if prev == Some(0) {
            // User already disabled toast notifications globally; don't touch it.
            return false;
        }
        if crate::native::registry::write_hkcu_dword(NOTIF_KEY, TOAST_VAL, Some(0)).is_ok() {
            *guard = Some(prev);
            logger::info("Game tuning: suppressed Windows toast notifications during gameplay");
            true
        } else {
            false
        }
    } else {
        let prev = match SAVED_TOAST_PREF.lock() {
            Ok(mut g) => g.take(),
            Err(_) => return false,
        };
        let Some(orig) = prev else {
            return false;
        };
        let _ = crate::native::registry::write_hkcu_dword(NOTIF_KEY, TOAST_VAL, orig);
        logger::info("Game tuning: restored Windows toast notifications");
        true
    }
}

/// ISLC-style ultra-low-overhead standby memory guard: wakes every 30 seconds ONLY while a game is
/// running; if available physical RAM falls below 2048 MiB (on >= 8 GiB hosts), purges low-priority
/// standby pages (excluding `game_pid`) to prevent long-session DX12 micro-stutters.
pub fn set_standby_guard(active: bool, game_pid: u32) -> bool {
    let _lifecycle = STANDBY_GUARD_LIFECYCLE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if active {
        STANDBY_GUARD_GAME_PID.store(game_pid, Ordering::SeqCst);
        if STANDBY_GUARD_ACTIVE.load(Ordering::SeqCst) {
            return true;
        }
        if let Ok(mut g) = STANDBY_GUARD_THREAD.lock() {
            if let Some(h) = g.take() {
                let _ = h.join();
            }
        }
        if let Ok(mut stop) = STANDBY_GUARD_SIGNAL.0.lock() {
            *stop = false;
        }
        STANDBY_GUARD_ACTIVE.store(true, Ordering::SeqCst);
        let handle = std::thread::Builder::new()
            .name("md-standby-guard".into())
            .spawn(move || {
                use windows_sys::Win32::System::SystemInformation::{
                    GlobalMemoryStatusEx, MEMORYSTATUSEX,
                };
                let (lock, cvar) = &STANDBY_GUARD_SIGNAL;
                while STANDBY_GUARD_ACTIVE.load(Ordering::SeqCst) {
                    let guard = match lock.lock() {
                        Ok(g) => g,
                        Err(_) => break,
                    };
                    let (g, _) = match cvar.wait_timeout(guard, Duration::from_secs(30)) {
                        Ok(res) => res,
                        Err(_) => break,
                    };
                    if *g || !STANDBY_GUARD_ACTIVE.load(Ordering::SeqCst) {
                        break;
                    }
                    drop(g);

                    let mut ms: MEMORYSTATUSEX = unsafe { zeroed() };
                    ms.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
                    let ok = unsafe { GlobalMemoryStatusEx(&mut ms) } != 0;
                    if !ok {
                        continue;
                    }
                    let total_mib = ms.ullTotalPhys / (1024 * 1024);
                    let avail_mib = ms.ullAvailPhys / (1024 * 1024);
                    if total_mib >= 8192 && avail_mib < 2048 {
                        let privileged = win32::is_elevated();
                        let cur_pid = STANDBY_GUARD_GAME_PID.load(Ordering::SeqCst);
                        let mut excluded = process_arbiter::collect_process_tree_pids_live(cur_pid);
                        if excluded.is_empty() && cur_pid > 4 {
                            excluded.push(cur_pid);
                        }
                        let rep = memory_trim::optimize_standby_guard(privileged, &excluded);
                        logger::info(&format!(
                            "Game tuning: standby guard triggered (avail={avail_mib} MiB -> reclaimed={:.1} MiB)",
                            rep.reclaimed_mib
                        ));
                    }
                }
            });
        match handle {
            Ok(h) => {
                if let Ok(mut g) = STANDBY_GUARD_THREAD.lock() {
                    *g = Some(h);
                }
                true
            }
            Err(_) => {
                STANDBY_GUARD_ACTIVE.store(false, Ordering::SeqCst);
                false
            }
        }
    } else {
        STANDBY_GUARD_GAME_PID.store(0, Ordering::SeqCst);
        if !STANDBY_GUARD_ACTIVE.swap(false, Ordering::SeqCst) {
            if let Ok(mut g) = STANDBY_GUARD_THREAD.lock() {
                if let Some(h) = g.take() {
                    let _ = h.join();
                }
            }
            return false;
        }
        if let Ok(mut stop) = STANDBY_GUARD_SIGNAL.0.lock() {
            *stop = true;
            STANDBY_GUARD_SIGNAL.1.notify_all();
        }
        if let Ok(mut g) = STANDBY_GUARD_THREAD.lock() {
            if let Some(h) = g.take() {
                let _ = h.join();
            }
        }
        true
    }
}

/// Applies, live-updates, rescans, or disables game background throttling via `process_arbiter`.
pub fn apply_or_update_background_throttling(
    game_pid: u32,
    tier: u8,
    whitelisted_exes: &[String],
) -> usize {
    process_arbiter::apply_game_throttles(game_pid, tier, whitelisted_exes)
}

/// Releases all arbiter-managed game background throttling leases.
pub fn release_background_throttling() {
    process_arbiter::release_game_throttles();
}

pub fn restore_background_throttles(saved: &[SavedBgThrottle]) {
    if saved.is_empty() {
        return;
    }
    let mut restored = 0usize;
    let restored_pids: HashSet<u32> = saved.iter().map(|s| s.pid).collect();
    for s in saved {
        if s.pid <= 4 {
            continue;
        }
        unsafe {
            let h = OpenProcess(
                PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                s.pid,
            );
            if h.is_null() {
                continue;
            }
            // Guard against PID reuse before restoring attributes; fail closed on unverifiable identity.
            if !process_matches_identity(h, s.created, &s.exe_name) {
                CloseHandle(h);
                continue;
            }
            if s.priority_changed && s.prev_priority != 0 {
                let _ = SetPriorityClass(h, s.prev_priority);
            }
            if s.throttling_changed {
                let clear = PROCESS_POWER_THROTTLING_STATE {
                    Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                    ControlMask: 0,
                    StateMask: 0,
                };
                let _ = SetProcessInformation(
                    h,
                    ProcessPowerThrottling,
                    (&clear as *const PROCESS_POWER_THROTTLING_STATE).cast::<c_void>(),
                    size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
                );
            }
            if let Some(prev_mem) = s.prev_mem_prio {
                let mem_info = MEMORY_PRIORITY_INFORMATION {
                    MemoryPriority: prev_mem,
                };
                let _ = SetProcessInformation(
                    h,
                    ProcessMemoryPriority,
                    (&mem_info as *const MEMORY_PRIORITY_INFORMATION).cast::<c_void>(),
                    size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
                );
            }
            if let Some(prev_io) = s.prev_io_prio {
                let _ = nt_set_io_priority(h, prev_io);
            }
            if let Some(ref prev_sets) = s.prev_cpu_sets {
                use windows::Win32::Foundation::HANDLE;
                use windows::Win32::System::Threading::SetProcessDefaultCpuSets;
                let h_win = HANDLE(h);
                if prev_sets.is_empty() {
                    let _ = SetProcessDefaultCpuSets(h_win, None);
                } else {
                    let _ = SetProcessDefaultCpuSets(h_win, Some(prev_sets));
                }
            }
            CloseHandle(h);
            restored += 1;
        }
    }
    if let Ok(mut g) = ACTIVE_BG_THROTTLES.lock() {
        g.retain(|item| !restored_pids.contains(&item.pid));
    }
    if restored > 0 {
        logger::info(&format!(
            "Game tuning: restored {restored}/{} throttled background processes",
            saved.len()
        ));
    }
}

/// Installs/removes an on-demand low-level keyboard hook that swallows `LWin`/`RWin` ONLY while
/// `game_hwnd` is the foreground window. Zero hook/thread exists when disabled.
pub fn set_game_win_key_lock(lock: bool, game_hwnd: isize) -> bool {
    WIN_LOCK_GAME_HWND.store(game_hwnd, Ordering::SeqCst);
    if lock {
        if WIN_LOCK_ACTIVE.swap(true, Ordering::SeqCst) {
            return true;
        }
        let handle = std::thread::Builder::new()
            .name("md-win-lock".into())
            .spawn(|| {
                unsafe extern "system" fn ll_kbd_proc(
                    code: i32,
                    wparam: WPARAM,
                    lparam: LPARAM,
                ) -> LRESULT {
                    if code >= 0 && WIN_LOCK_ACTIVE.load(Ordering::Relaxed) {
                        let msg = wparam as u32;
                        if matches!(msg, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP) {
                            let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
                            let vk = kb.vkCode as u16;
                            if vk == VK_LWIN || vk == VK_RWIN {
                                let target = WIN_LOCK_GAME_HWND.load(Ordering::Relaxed);
                                let fg = GetForegroundWindow() as isize;
                                if target != 0 && fg == target {
                                    return 1;
                                }
                            }
                        }
                    }
                    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
                }

                unsafe {
                    let mut msg: MSG = zeroed();
                    let _ = PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
                    WIN_LOCK_TID.store(GetCurrentThreadId(), Ordering::SeqCst);
                    if !WIN_LOCK_ACTIVE.load(Ordering::SeqCst) {
                        WIN_LOCK_TID.store(0, Ordering::SeqCst);
                        return;
                    }
                    let hook: HHOOK = SetWindowsHookExW(
                        WH_KEYBOARD_LL,
                        Some(ll_kbd_proc),
                        std::ptr::null_mut(),
                        0,
                    );
                    if hook.is_null() {
                        WIN_LOCK_ACTIVE.store(false, Ordering::SeqCst);
                        WIN_LOCK_TID.store(0, Ordering::SeqCst);
                        return;
                    }
                    while WIN_LOCK_ACTIVE.load(Ordering::SeqCst)
                        && GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0
                    {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let _ = UnhookWindowsHookEx(hook);
                    WIN_LOCK_TID.store(0, Ordering::SeqCst);
                }
            });
        match handle {
            Ok(h) => {
                if let Ok(mut g) = WIN_LOCK_THREAD.lock() {
                    *g = Some(h);
                }
                logger::info("Game tuning: Win-key lock enabled for foreground game");
                true
            }
            Err(_) => {
                WIN_LOCK_ACTIVE.store(false, Ordering::SeqCst);
                false
            }
        }
    } else {
        if !WIN_LOCK_ACTIVE.swap(false, Ordering::SeqCst) {
            return false;
        }
        WIN_LOCK_GAME_HWND.store(0, Ordering::SeqCst);
        let mut tid = WIN_LOCK_TID.load(Ordering::SeqCst);
        if tid == 0 {
            let has_thread = WIN_LOCK_THREAD.lock().ok().is_some_and(|g| g.is_some());
            if has_thread {
                for _ in 0..25 {
                    std::thread::sleep(Duration::from_millis(2));
                    tid = WIN_LOCK_TID.load(Ordering::SeqCst);
                    if tid != 0 {
                        break;
                    }
                    if WIN_LOCK_THREAD
                        .lock()
                        .ok()
                        .is_some_and(|g| g.as_ref().is_some_and(|h| h.is_finished()))
                    {
                        break;
                    }
                }
            }
        }
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
        }
        if let Ok(mut g) = WIN_LOCK_THREAD.lock() {
            if let Some(h) = g.take() {
                let _ = h.join();
            }
        }
        logger::info("Game tuning: Win-key lock released");
        true
    }
}

pub fn restore_runtime_baseline(base: &RuntimeTuningBaseline) {
    if base.xbox_on_demand_mode > 0 {
        let _ = apply_xbox_on_demand_exit_restore(base.xbox_on_demand_mode);
    }
    if base.win_key_locked {
        set_game_win_key_lock(false, 0);
    }
    if base.keep_awake_applied {
        set_game_keep_awake(false);
    }
    if base.notifications_suppressed {
        set_suppress_notifications(false);
    }
    if base.standby_guard_active {
        set_standby_guard(false, 0);
    }
    if base.timer_raised {
        set_high_res_timer(false);
    }
    if base.bg_throttle_tier > 0 || base.bg_throttled_count > 0 {
        release_background_throttling();
    }
    if !base.bg_throttled.is_empty() {
        restore_background_throttles(&base.bg_throttled);
    }
    if let Some(ref pb) = base.proc_boost {
        restore_process_boost(pb);
    }
}

/// Ensures no global timer resolution, Win-key hook, keep-awake flag, standby guard, toast
/// suppression, on-demand Xbox capture session, or throttled background process lingers on shutdown.
pub fn restore_orphaned_xbox_baseline() {
    if load_xbox_baseline().is_some() {
        let _ = apply_xbox_on_demand_exit_restore(1);
    }
}

pub fn cleanup_all() {
    let active_xbox = XBOX_ACTIVE_MODE.swap(0, Ordering::SeqCst);
    let restore_mode = if active_xbox > 0 {
        active_xbox
    } else if load_xbox_baseline().is_some() {
        1
    } else {
        0
    };
    if restore_mode > 0 {
        let _ = apply_xbox_on_demand_exit_restore(restore_mode);
    }
    set_game_win_key_lock(false, 0);
    set_game_keep_awake(false);
    set_suppress_notifications(false);
    set_standby_guard(false, 0);
    set_high_res_timer(false);
    process_arbiter::cleanup_all_game_leases();
    let leftover = ACTIVE_BG_THROTTLES
        .lock()
        .ok()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default();
    if !leftover.is_empty() {
        restore_background_throttles(&leftover);
    }
}

fn is_xbox_cleanup_target(exe_lower: &str, mode: u8) -> bool {
    if mode == 0 || exe_lower.is_empty() {
        return false;
    }
    if XBOX_CAPTURE_OVERLAY_EXES.contains(&exe_lower) {
        return true;
    }
    mode >= 2 && XBOX_COMPANION_TRAY_EXES.contains(&exe_lower)
}

/// Enumerates per-session `BcastDVRUserService_<luid>` instances (plus template fallback if active).
/// Base Xbox auth/login/store/input services are strictly excluded by prefix.
fn find_bcast_dvr_services() -> Vec<(String, u32)> {
    // Include per-user service instances (`SERVICE_USER_SERVICE = 0x40 | SERVICE_USERSERVICE_INSTANCE = 0x80`).
    const SERVICE_TYPE_WITH_USER_INSTANCES: u32 = SERVICE_WIN32 | 0x0000_0040 | 0x0000_0080;
    let mut out = Vec::new();
    unsafe {
        let scm = OpenSCManagerW(
            std::ptr::null(),
            std::ptr::null(),
            SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE,
        );
        if scm.is_null() {
            return out;
        }
        let mut bytes_needed = 0u32;
        let mut svc_count = 0u32;
        let mut resume_handle = 0u32;
        let _ = EnumServicesStatusExW(
            scm,
            SC_ENUM_PROCESS_INFO,
            SERVICE_TYPE_WITH_USER_INSTANCES,
            SERVICE_STATE_ALL,
            std::ptr::null_mut(),
            0,
            &mut bytes_needed,
            &mut svc_count,
            &mut resume_handle,
            std::ptr::null(),
        );
        if bytes_needed > 0 {
            let mut buf = vec![0u8; bytes_needed as usize + 1024];
            resume_handle = 0;
            let mut ok = EnumServicesStatusExW(
                scm,
                SC_ENUM_PROCESS_INFO,
                SERVICE_TYPE_WITH_USER_INSTANCES,
                SERVICE_STATE_ALL,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut bytes_needed,
                &mut svc_count,
                &mut resume_handle,
                std::ptr::null(),
            );
            if ok == 0 && windows_sys::Win32::Foundation::GetLastError() == ERROR_MORE_DATA {
                buf.resize(bytes_needed as usize + 1024, 0);
                resume_handle = 0;
                ok = EnumServicesStatusExW(
                    scm,
                    SC_ENUM_PROCESS_INFO,
                    SERVICE_TYPE_WITH_USER_INSTANCES,
                    SERVICE_STATE_ALL,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut bytes_needed,
                    &mut svc_count,
                    &mut resume_handle,
                    std::ptr::null(),
                );
            }
            if ok != 0 && svc_count > 0 {
                let entries = std::slice::from_raw_parts(
                    buf.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>(),
                    svc_count as usize,
                );
                let mut instances = Vec::new();
                let mut template = Vec::new();
                for entry in entries {
                    if entry.lpServiceName.is_null() {
                        continue;
                    }
                    let mut len = 0usize;
                    while *entry.lpServiceName.add(len) != 0 {
                        len += 1;
                    }
                    let name = String::from_utf16_lossy(std::slice::from_raw_parts(
                        entry.lpServiceName,
                        len,
                    ));
                    let lower = name.to_ascii_lowercase();
                    if lower.starts_with("bcastdvruserservice_") {
                        instances.push((name, entry.ServiceStatusProcess.dwCurrentState));
                    } else if lower == BCAST_DVR_SERVICE_PREFIX {
                        template.push((name, entry.ServiceStatusProcess.dwCurrentState));
                    }
                }
                if !instances.is_empty() {
                    out = instances;
                } else {
                    out = template;
                }
            }
        }
        let _ = CloseServiceHandle(scm);
    }
    out
}

fn start_bcast_dvr_services() -> usize {
    let services = find_bcast_dvr_services();
    if services.is_empty() {
        return 0;
    }
    let mut started = 0usize;
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return 0;
        }
        for (name, state) in services {
            if state == SERVICE_RUNNING || state == SERVICE_START_PENDING {
                continue;
            }
            let wname = crate::native::sys_util::wide(&name);
            let svc = OpenServiceW(scm, wname.as_ptr(), SERVICE_QUERY_STATUS | SERVICE_START);
            if svc.is_null() {
                continue;
            }
            let ok = StartServiceW(svc, 0, std::ptr::null());
            if ok != 0
                || windows_sys::Win32::Foundation::GetLastError() == ERROR_SERVICE_ALREADY_RUNNING
            {
                started += 1;
            }
            let _ = CloseServiceHandle(svc);
        }
        let _ = CloseServiceHandle(scm);
    }
    started
}

fn stop_bcast_dvr_services(expected_gen: u64) -> usize {
    let services = find_bcast_dvr_services();
    if services.is_empty() {
        return 0;
    }
    let mut stopped = 0usize;
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return 0;
        }
        for (name, state) in services {
            if XBOX_CAPTURE_GEN.load(Ordering::SeqCst) != expected_gen {
                break;
            }
            if state == SERVICE_STOPPED {
                continue;
            }
            let wname = crate::native::sys_util::wide(&name);
            let svc = OpenServiceW(scm, wname.as_ptr(), SERVICE_QUERY_STATUS | SERVICE_STOP);
            if svc.is_null() {
                continue;
            }
            let mut st: SERVICE_STATUS = zeroed();
            let ok = ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
            if ok != 0 || windows_sys::Win32::Foundation::GetLastError() == ERROR_SERVICE_NOT_ACTIVE
            {
                let deadline = Instant::now() + Duration::from_millis(1200);
                while Instant::now() < deadline {
                    if XBOX_CAPTURE_GEN.load(Ordering::SeqCst) != expected_gen {
                        break;
                    }
                    let mut ssp: SERVICE_STATUS_PROCESS = zeroed();
                    let mut needed = 0u32;
                    let qok = QueryServiceStatusEx(
                        svc,
                        SC_STATUS_PROCESS_INFO,
                        (&mut ssp as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
                        size_of::<SERVICE_STATUS_PROCESS>() as u32,
                        &mut needed,
                    );
                    if qok != 0 && ssp.dwCurrentState == SERVICE_STOPPED {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                stopped += 1;
            }
            let _ = CloseServiceHandle(svc);
        }
        let _ = CloseServiceHandle(scm);
    }
    stopped
}

fn terminate_exes_matching<F>(predicate: F) -> usize
where
    F: Fn(&str) -> bool,
{
    let self_pid = unsafe { GetCurrentProcessId() };
    let mut targets: Vec<(u32, String)> = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return 0;
        }
        let mut pe = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..zeroed()
        };
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                let len = pe
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(pe.szExeFile.len());
                if len > 0 && pe.th32ProcessID > 4 && pe.th32ProcessID != self_pid {
                    let exe = String::from_utf16_lossy(&pe.szExeFile[..len])
                        .trim()
                        .to_ascii_lowercase();
                    if predicate(&exe) {
                        targets.push((pe.th32ProcessID, exe));
                    }
                }
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }

    let mut killed = 0usize;
    for (pid, exe_lower) in targets {
        unsafe {
            let h = OpenProcess(
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            );
            if h.is_null() {
                continue;
            }
            let same_exe = query_process_basename(h)
                .map(|cur| cur.eq_ignore_ascii_case(&exe_lower))
                .unwrap_or(false);
            if same_exe && TerminateProcess(h, 0) != 0 {
                killed += 1;
            }
            let _ = CloseHandle(h);
        }
    }
    killed
}

/// Queries live status of Xbox Game Bar capture registry switches, `BcastDVRUserService_*`, and
/// running capture/tray processes. Zero polling; only called on user view refresh.
pub fn query_xbox_capture_status() -> XboxCaptureStatus {
    let reg_dvr =
        crate::native::registry::read_hkcu_dword(GAME_CONFIG_STORE_KEY, "GameDVR_Enabled")
            == Some(1);
    let reg_cap =
        crate::native::registry::read_hkcu_dword(GAME_DVR_KEY, "AppCaptureEnabled") == Some(1);
    let reg_nexus =
        crate::native::registry::read_hkcu_dword(GAME_BAR_KEY, "UseNexusForGameBarEnabled")
            == Some(1);
    let historical =
        crate::native::registry::read_hkcu_dword(GAME_DVR_KEY, "HistoricalCaptureEnabled")
            == Some(1);

    let services = find_bcast_dvr_services();
    let bcast_service_running = services.iter().any(|(_, st)| *st == SERVICE_RUNNING);
    let bcast_service_name = services.first().map(|(n, _)| n.clone());

    let mut running_capture_procs = 0usize;
    let mut running_tray_procs = 0usize;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if !snap.is_null() && snap != INVALID_HANDLE_VALUE {
            let mut pe = PROCESSENTRY32W {
                dwSize: size_of::<PROCESSENTRY32W>() as u32,
                ..zeroed()
            };
            if Process32FirstW(snap, &mut pe) != 0 {
                loop {
                    let len = pe
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(pe.szExeFile.len());
                    if len > 0 {
                        let exe = String::from_utf16_lossy(&pe.szExeFile[..len])
                            .trim()
                            .to_ascii_lowercase();
                        if XBOX_CAPTURE_OVERLAY_EXES.contains(&exe.as_str()) {
                            running_capture_procs += 1;
                        } else if XBOX_COMPANION_TRAY_EXES.contains(&exe.as_str()) {
                            running_tray_procs += 1;
                        }
                    }
                    if Process32NextW(snap, &mut pe) == 0 {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
        }
    }

    XboxCaptureStatus {
        capture_reg_enabled: reg_dvr && reg_cap && reg_nexus,
        historical_capture_enabled: historical,
        bcast_service_running,
        bcast_service_name,
        running_capture_procs,
        running_tray_procs,
    }
}

/// Brings up Xbox Game Bar quick-screenshot capture on game entry while keeping background replay
/// recording (`HistoricalCaptureEnabled`) strictly `0` and leaving all base Xbox login/auth/store
/// services untouched.
pub fn apply_xbox_on_demand_enter(mode: u8) -> (u8, XboxActionReport) {
    let eff = mode.min(2);
    if eff == 0 {
        return (0, XboxActionReport::default());
    }
    let my_gen = XBOX_CAPTURE_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let _guard = match XBOX_CAPTURE_LOCK.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    if XBOX_CAPTURE_GEN.load(Ordering::SeqCst) != my_gen {
        return (0, XboxActionReport::default());
    }

    let prev_dvr =
        crate::native::registry::read_hkcu_dword(GAME_CONFIG_STORE_KEY, "GameDVR_Enabled");
    let prev_cap = crate::native::registry::read_hkcu_dword(GAME_DVR_KEY, "AppCaptureEnabled");
    let prev_nexus =
        crate::native::registry::read_hkcu_dword(GAME_BAR_KEY, "UseNexusForGameBarEnabled");
    let prev_historical =
        crate::native::registry::read_hkcu_dword(GAME_DVR_KEY, "HistoricalCaptureEnabled");
    if let Ok(mut saved) = SAVED_XBOX_BASELINE.lock() {
        if saved.is_none() {
            if let Some(persisted) = load_xbox_baseline() {
                *saved = Some(persisted);
            } else {
                let prev_bcast_running = find_bcast_dvr_services()
                    .iter()
                    .any(|(_, st)| *st == SERVICE_RUNNING);
                let baseline = SavedXboxBaseline {
                    prev_dvr,
                    prev_cap,
                    prev_nexus,
                    prev_historical,
                    prev_bcast_running,
                };
                persist_xbox_baseline(&baseline);
                *saved = Some(baseline);
            }
        }
    }
    let reg_changed = prev_dvr != Some(1) || prev_cap != Some(1) || prev_nexus != Some(1);

    let _ = crate::native::registry::write_hkcu_dword(
        GAME_CONFIG_STORE_KEY,
        "GameDVR_Enabled",
        Some(1),
    );
    let _ = crate::native::registry::write_hkcu_dword(GAME_DVR_KEY, "AppCaptureEnabled", Some(1));
    let _ = crate::native::registry::write_hkcu_dword(
        GAME_BAR_KEY,
        "UseNexusForGameBarEnabled",
        Some(1),
    );
    // Keep background replay recording OFF to avoid continuous RAM/GPU encode overhead.
    let _ = crate::native::registry::write_hkcu_dword(
        GAME_DVR_KEY,
        "HistoricalCaptureEnabled",
        Some(0),
    );

    let services_changed = start_bcast_dvr_services();
    let procs_terminated = if reg_changed {
        // Recycle stale GameBar / GameBarFTServer so next hotkey/Xbox button reloads enabled config.
        terminate_exes_matching(|exe| XBOX_CAPTURE_RECYCLE_EXES.contains(&exe))
    } else {
        0
    };

    XBOX_ACTIVE_MODE.store(eff, Ordering::SeqCst);
    logger::info(&format!(
        "Game tuning: Xbox on-demand capture ready (mode={eff}, reg_changed={reg_changed}, bcast_started={services_changed}, recycled={procs_terminated})"
    ));
    (
        eff,
        XboxActionReport {
            services_changed,
            procs_terminated,
            reg_changed,
        },
    )
}

fn apply_xbox_hibernate_locked(eff: u8, my_gen: u64) -> XboxActionReport {
    let prev_dvr =
        crate::native::registry::read_hkcu_dword(GAME_CONFIG_STORE_KEY, "GameDVR_Enabled");
    let prev_cap = crate::native::registry::read_hkcu_dword(GAME_DVR_KEY, "AppCaptureEnabled");
    let prev_nexus =
        crate::native::registry::read_hkcu_dword(GAME_BAR_KEY, "UseNexusForGameBarEnabled");
    let reg_changed = prev_dvr != Some(0) || prev_cap != Some(0) || prev_nexus != Some(0);

    let _ = crate::native::registry::write_hkcu_dword(
        GAME_CONFIG_STORE_KEY,
        "GameDVR_Enabled",
        Some(0),
    );
    let _ = crate::native::registry::write_hkcu_dword(GAME_DVR_KEY, "AppCaptureEnabled", Some(0));
    let _ = crate::native::registry::write_hkcu_dword(
        GAME_BAR_KEY,
        "UseNexusForGameBarEnabled",
        Some(0),
    );
    let _ = crate::native::registry::write_hkcu_dword(
        GAME_DVR_KEY,
        "HistoricalCaptureEnabled",
        Some(0),
    );

    let services_changed = stop_bcast_dvr_services(my_gen);
    if XBOX_CAPTURE_GEN.load(Ordering::SeqCst) != my_gen {
        return XboxActionReport::default();
    }
    let procs_terminated = terminate_exes_matching(|exe| is_xbox_cleanup_target(exe, eff));
    XBOX_ACTIVE_MODE.store(0, Ordering::SeqCst);
    logger::info(&format!(
        "Game tuning: Xbox on-demand capture hibernated (mode={eff}, reg_changed={reg_changed}, bcast_stopped={services_changed}, killed={procs_terminated})"
    ));
    XboxActionReport {
        services_changed,
        procs_terminated,
        reg_changed,
    }
}

/// Restores the user's pre-game Xbox capture state on automatic game exit / shutdown.
/// When the user originally had capture or `BcastDVRUserService` enabled, restores their exact
/// registry DWORDs and leaves `BcastDVRUserService` and overlay processes running; otherwise
/// hibernates capture like `apply_xbox_on_demand_exit`.
pub fn apply_xbox_on_demand_exit_restore(mode: u8) -> XboxActionReport {
    let eff = mode.min(2);
    if eff == 0 {
        return XboxActionReport::default();
    }
    let my_gen = XBOX_CAPTURE_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let _guard = match XBOX_CAPTURE_LOCK.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    if XBOX_CAPTURE_GEN.load(Ordering::SeqCst) != my_gen {
        return XboxActionReport::default();
    }
    let baseline = SAVED_XBOX_BASELINE
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .or_else(load_xbox_baseline);
    if let Some(b) = baseline.filter(|b| {
        b.prev_dvr == Some(1)
            || b.prev_cap == Some(1)
            || b.prev_nexus == Some(1)
            || b.prev_bcast_running
    }) {
        let services_changed = if !b.prev_bcast_running {
            stop_bcast_dvr_services(my_gen)
        } else {
            0
        };
        if XBOX_CAPTURE_GEN.load(Ordering::SeqCst) != my_gen {
            return XboxActionReport::default();
        }
        let cur_dvr =
            crate::native::registry::read_hkcu_dword(GAME_CONFIG_STORE_KEY, "GameDVR_Enabled");
        let cur_cap = crate::native::registry::read_hkcu_dword(GAME_DVR_KEY, "AppCaptureEnabled");
        let cur_nexus =
            crate::native::registry::read_hkcu_dword(GAME_BAR_KEY, "UseNexusForGameBarEnabled");
        let cur_hist =
            crate::native::registry::read_hkcu_dword(GAME_DVR_KEY, "HistoricalCaptureEnabled");
        let reg_changed = cur_dvr != b.prev_dvr
            || cur_cap != b.prev_cap
            || cur_nexus != b.prev_nexus
            || cur_hist != b.prev_historical;

        let _ = crate::native::registry::write_hkcu_dword(
            GAME_CONFIG_STORE_KEY,
            "GameDVR_Enabled",
            b.prev_dvr,
        );
        let _ = crate::native::registry::write_hkcu_dword(
            GAME_DVR_KEY,
            "AppCaptureEnabled",
            b.prev_cap,
        );
        let _ = crate::native::registry::write_hkcu_dword(
            GAME_BAR_KEY,
            "UseNexusForGameBarEnabled",
            b.prev_nexus,
        );
        let _ = crate::native::registry::write_hkcu_dword(
            GAME_DVR_KEY,
            "HistoricalCaptureEnabled",
            b.prev_historical,
        );
        if let Ok(mut saved) = SAVED_XBOX_BASELINE.lock() {
            *saved = None;
        }
        clear_xbox_baseline();
        XBOX_ACTIVE_MODE.store(0, Ordering::SeqCst);
        logger::info(&format!(
            "Game tuning: Xbox capture baseline restored (mode={eff}, reg_changed={reg_changed}, bcast_stopped={services_changed})"
        ));
        return XboxActionReport {
            services_changed,
            procs_terminated: 0,
            reg_changed,
        };
    }
    let report = apply_xbox_hibernate_locked(eff, my_gen);
    if XBOX_CAPTURE_GEN.load(Ordering::SeqCst) == my_gen {
        if let Ok(mut saved) = SAVED_XBOX_BASELINE.lock() {
            *saved = None;
        }
        clear_xbox_baseline();
    }
    report
}

/// Disables quick-screenshot capture switches, stops `BcastDVRUserService_*`, and exits idle
/// Game Bar overlay processes (plus `XboxPcTray.exe`/`XboxPcAppFT.exe` in mode 2). Never stops
/// base Xbox login/auth/store/controller services (`XblAuthManager`, `GamingServices`, `XboxService`).
pub fn apply_xbox_on_demand_exit(mode: u8) -> XboxActionReport {
    let eff = mode.min(2);
    if eff == 0 {
        return XboxActionReport::default();
    }
    let my_gen = XBOX_CAPTURE_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let _guard = match XBOX_CAPTURE_LOCK.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    if XBOX_CAPTURE_GEN.load(Ordering::SeqCst) != my_gen {
        return XboxActionReport::default();
    }
    let report = apply_xbox_hibernate_locked(eff, my_gen);
    if XBOX_CAPTURE_GEN.load(Ordering::SeqCst) == my_gen {
        if let Ok(mut saved) = SAVED_XBOX_BASELINE.lock() {
            *saved = None;
        }
        clear_xbox_baseline();
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::process_arbiter::{classify_throttle_target, ThrottleClass};

    #[test]
    fn process_boost_ignores_system_pids() {
        assert!(apply_process_boost(0, true, true).is_none());
        assert!(apply_process_boost(4, true, true).is_none());
    }

    #[test]
    fn high_res_timer_roundtrips_cleanly() {
        struct TimerGuard;
        impl Drop for TimerGuard {
            fn drop(&mut self) {
                let _ = set_high_res_timer(false);
            }
        }
        let _guard = TimerGuard;
        assert!(set_high_res_timer(true));
        assert!(is_high_res_timer_active());
        assert!(set_high_res_timer(false));
        assert!(!is_high_res_timer_active());
    }

    #[test]
    fn bg_throttle_protects_critical_and_whitelisted_exes() {
        let wl: HashSet<String> = ["customgame.exe".into(), "msedge.exe".into()]
            .into_iter()
            .collect();
        // Critical OS, audio, voice, and anti-cheat processes must never be throttled.
        for critical in [
            "dwm.exe",
            "audiodg.exe",
            "discord.exe",
            "kook.exe",
            "easyanticheat_eos.exe",
            "runtimebroker.exe",
            "magicdeck.exe",
        ] {
            assert_eq!(
                classify_throttle_target(critical, 2, false, &wl),
                ThrottleClass::None
            );
        }
        // Whitelisted app is protected even in tier 2.
        assert_eq!(
            classify_throttle_target("msedge.exe", 2, false, &wl),
            ThrottleClass::None
        );
        // Tier 1 hits noisy Windows maintenance tasks, skips browsers.
        assert_eq!(
            classify_throttle_target("searchindexer.exe", 1, false, &wl),
            ThrottleClass::SystemMaintenance
        );
        assert_eq!(
            classify_throttle_target("tiworker.exe", 1, false, &wl),
            ThrottleClass::SystemMaintenance
        );
        assert_eq!(
            classify_throttle_target("chrome.exe", 1, false, &wl),
            ThrottleClass::None
        );
        // Tier 2 additionally throttles background user apps as UserBackground.
        assert_eq!(
            classify_throttle_target("chrome.exe", 2, false, &wl),
            ThrottleClass::UserBackground
        );
        // Tier 0 disables all throttling.
        assert_eq!(
            classify_throttle_target("searchindexer.exe", 0, true, &wl),
            ThrottleClass::None
        );
    }

    #[test]
    fn xbox_cleanup_targets_only_overlay_and_tray_never_base_services() {
        assert!(!is_xbox_cleanup_target("gamebar.exe", 0));
        assert!(is_xbox_cleanup_target("gamebar.exe", 1));
        assert!(is_xbox_cleanup_target("gamebarftserver.exe", 1));
        assert!(is_xbox_cleanup_target("gamebarpresencewriter.exe", 1));
        assert!(is_xbox_cleanup_target("xboxgamebarwidgets.exe", 1));
        assert!(!is_xbox_cleanup_target("xboxpctray.exe", 1));
        assert!(!is_xbox_cleanup_target("xboxpcappft.exe", 1));
        assert!(is_xbox_cleanup_target("xboxpctray.exe", 2));
        assert!(is_xbox_cleanup_target("xboxpcappft.exe", 2));

        // Base Xbox auth/store/controller services & main Xbox app must never be terminated.
        for protected in [
            "gamingservices.exe",
            "gamingservicesnet.exe",
            "xboxservice.exe",
            "xboxpcapp.exe",
            "svchost.exe",
            "explorer.exe",
            "dwm.exe",
        ] {
            assert!(!is_xbox_cleanup_target(protected, 2));
        }

        // BcastDVR service discovery must never return auth/base Xbox services.
        for (name, _) in find_bcast_dvr_services() {
            assert!(
                name.to_ascii_lowercase()
                    .starts_with(BCAST_DVR_SERVICE_PREFIX),
                "unexpected service matched: {name}"
            );
        }
    }
}
