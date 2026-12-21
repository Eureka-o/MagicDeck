//! Reversible, anti-cheat-safe game runtime performance tunings.
//!
//! Every tuner here:
//! - Uses standard Windows APIs only (zero DLL injection, zero unsigned kernel drivers).
//! - Is dormant outside games (zero background threads or hooks when idle).
//! - Saves prior state and restores cleanly on game exit or daemon shutdown.

use crate::features::{gpu_oc, keep_awake, memory_trim};
use crate::maintenance::logger;
use crate::native::win32;
use std::collections::HashSet;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT,
    SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_STATUS_PROCESS,
    SERVICE_WIN32_OWN_PROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, GetPriorityClass, OpenProcess, SetPriorityClass,
    SetProcessInformation, ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS,
    IDLE_PRIORITY_CLASS, MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_LOW, MEMORY_PRIORITY_NORMAL,
    MEMORY_PRIORITY_VERY_LOW, NORMAL_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION,
    ProcessMemoryPriority, ProcessPowerThrottling,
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

static TIMER_RES_ACTIVE: AtomicBool = AtomicBool::new(false);
static TIMER_RES_VALUE: AtomicU32 = AtomicU32::new(0);
static GAME_KEEP_AWAKE_ACTIVE: AtomicBool = AtomicBool::new(false);

static WIN_LOCK_ACTIVE: AtomicBool = AtomicBool::new(false);
static WIN_LOCK_GAME_HWND: AtomicIsize = AtomicIsize::new(0);
static WIN_LOCK_TID: AtomicU32 = AtomicU32::new(0);
static WIN_LOCK_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static ACTIVE_BG_THROTTLES: Mutex<Vec<SavedBgThrottle>> = Mutex::new(Vec::new());
static STANDBY_GUARD_ACTIVE: AtomicBool = AtomicBool::new(false);
static STANDBY_GUARD_SIGNAL: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
static STANDBY_GUARD_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static SAVED_TOAST_PREF: Mutex<Option<Option<u32>>> = Mutex::new(None);

/// Critical OS, compositor, audio, voice, GPU driver, and anti-cheat processes that must NEVER be
/// throttled in any tier.
const CRITICAL_EXCLUDED_EXES: &[&str] = &[
    "system",
    "registry",
    "idle",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "winlogon.exe",
    "services.exe",
    "lsass.exe",
    "fontdrvhost.exe",
    "dwm.exe",
    "explorer.exe",
    "sihost.exe",
    "ctfmon.exe",
    "conhost.exe",
    "svchost.exe",
    "runtimebroker.exe",
    "applicationframehost.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "audiodg.exe",
    "gamingservices.exe",
    "gamingservicesnet.exe",
    "gameinputredistservice.exe",
    "gameinputrawinputproxy.exe",
    "xboxpcapp.exe",
    "xboxgamebar.exe",
    "nvdisplay.container.exe",
    "nvcontainer.exe",
    "igfxem.exe",
    "rtss.exe",
    "rtsshooksloader64.exe",
    "presentmon.exe",
    "magicdeck.exe",
    // Voice & streaming (keep audio/comms stutter-free)
    "discord.exe",
    "kook.exe",
    "yy.exe",
    "ts3client_win64.exe",
    "obs64.exe",
    "obs32.exe",
    // Anti-cheat services
    "easyanticheat.exe",
    "easyanticheat_eos.exe",
    "beservice.exe",
    "bedaisy.exe",
    "vgtray.exe",
    "vgc.exe",
    "ace-tray.exe",
    "sguard64.exe",
    "sguardsvc64.exe",
];

/// Tier 1: Noisy Windows indexing, update, telemetry, cloud-sync & background maintenance processes.
const TIER1_SYSTEM_BG_EXES: &[&str] = &[
    "searchindexer.exe",
    "searchprotocolhost.exe",
    "searchfilterhost.exe",
    "searchhost.exe",
    "tiworker.exe",
    "trustedinstaller.exe",
    "mousocoreworker.exe",
    "usoclient.exe",
    "musnotification.exe",
    "musnotificationux.exe",
    "waasmedicagent.exe",
    "sedlauncher.exe",
    "wuauclt.exe",
    "compattelrunner.exe",
    "devicecensus.exe",
    "diagtrack.exe",
    "wermgr.exe",
    "werfault.exe",
    "backgroundtaskhost.exe",
    "defrag.exe",
    "cleanmgr.exe",
    "dstokenclean.exe",
    "mpcmdrun.exe",
    "nissrv.exe",
    "widgets.exe",
    "widgetservice.exe",
    "phoneexperiencehost.exe",
    "crossdeviceresume.exe",
    "crossdeviceservice.exe",
    "copilot.exe",
    "m365copilot.exe",
    "gamebarpresencewriter.exe",
    "onedrive.exe",
    "onedrive.sync.service.exe",
    "microsoftedgeupdate.exe",
    "googleupdate.exe",
    "googlecrashhandler.exe",
    "googlecrashhandler64.exe",
    "adobearm.exe",
    "ccxprocess.exe",
    "cclibrary.exe",
    "creativecloud.exe",
    "armsvc.exe",
    "officeclicktorun.exe",
    "useroobebroker.exe",
    "wmiprvse.exe",
];

/// Tier 2 (additional): Heavy user background apps (browsers, IM, cloud drives, downloaders, IDEs).
const TIER2_USER_BG_EXES: &[&str] = &[
    "msedge.exe",
    "chrome.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "qq.exe",
    "wechat.exe",
    "weixin.exe",
    "wechatappex.exe",
    "dingtalk.exe",
    "feishu.exe",
    "lark.exe",
    "slack.exe",
    "teams.exe",
    "ms-teams.exe",
    "telegram.exe",
    "baidunetdisk.exe",
    "baidunetdiskhost.exe",
    "alidrive.exe",
    "quarkclouddrive.exe",
    "thunder.exe",
    "qbittorrent.exe",
    "aria2c.exe",
    "idm.exe",
    "code.exe",
    "cursor.exe",
    "windsurf.exe",
    "idea64.exe",
    "devenv.exe",
    "steamwebhelper.exe",
    "epicwebhelper.exe",
    "battle.net.exe",
    "eadesktop.exe",
    "eacefsubprocess.exe",
    "upc.exe",
    "ubisoftconnect.exe",
    "wps.exe",
    "wpscloudsvr.exe",
    "cloudmusic.exe",
    "qqmusic.exe",
    "spotify.exe",
    "bilibili.exe",
    "potplayer.exe",
    "potplayermini64.exe",
    "wallpaper32.exe",
    "wallpaper64.exe",
    "lively.exe",
    "rainmeter.exe",
];

/// Isolated own-process Windows services whose background bursts cause CPU/disk micro-stutters.
const THROTTLE_OWN_SERVICES: &[&str] = &[
    "WSearch",
    "DiagTrack",
    "SysMain",
    "UsoSvc",
    "wuauserv",
    "DoSvc",
    "BITS",
];

#[derive(Debug, Clone)]
pub struct SavedProcessBoost {
    pub pid: u32,
    pub prev_priority: u32,
    pub priority_changed: bool,
    pub throttling_changed: bool,
    pub prev_io_prio: Option<u32>,
    pub prev_cpu_sets: Option<Vec<u32>>,
}

#[derive(Debug, Clone)]
pub struct SavedBgThrottle {
    pub pid: u32,
    pub exe_name: String,
    pub prev_priority: u32,
    pub priority_changed: bool,
    pub throttling_changed: bool,
    pub prev_mem_prio: Option<u32>,
    pub prev_io_prio: Option<u32>,
    pub prev_cpu_sets: Option<Vec<u32>>,
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeTuningBaseline {
    pub prev_power_scheme_guid: Option<String>,
    pub prev_nv_power_mode: Option<String>,
    pub proc_boost: Option<SavedProcessBoost>,
    pub bg_throttled: Vec<SavedBgThrottle>,
    pub timer_raised: bool,
    pub standby_guard_active: bool,
    pub notifications_suppressed: bool,
    pub keep_awake_applied: bool,
    pub win_key_locked: bool,
}

/// Raises or releases Windows timer resolution via `NtSetTimerResolution` (`0.5 ms` -> `1.0 ms`).
pub fn set_high_res_timer(enable: bool) -> bool {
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

    if enable {
        if TIMER_RES_ACTIVE.load(Ordering::SeqCst) {
            return true;
        }
        let Some(nt_set) = resolve() else {
            return false;
        };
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
        false
    } else {
        if !TIMER_RES_ACTIVE.swap(false, Ordering::SeqCst) {
            return false;
        }
        let req = TIMER_RES_VALUE.swap(0, Ordering::SeqCst);
        if req != 0 {
            if let Some(nt_set) = resolve() {
                let mut current = 0u32;
                let _ = unsafe { nt_set(req, 0, &mut current) };
                logger::info("Game tuning: high-res timer released");
            }
        }
        true
    }
}

/// Raises a game process to `ABOVE_NORMAL_CLASS` (never downgrading `HIGH_CLASS`), disables
/// EcoQoS (`ProcessPowerThrottling`), boosts disk I/O priority when permitted, and optionally
/// soft-pins the game process to P-cores (`SetProcessDefaultCpuSets`) on hybrid CPUs.
/// Silently returns `None` if protected by kernel anti-cheat (`ERROR_ACCESS_DENIED`).
pub fn apply_process_boost(pid: u32, boost_priority: bool, pin_p_cores: bool) -> Option<SavedProcessBoost> {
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
        if priority_changed || throttling_changed || prev_io_prio.is_some() || prev_cpu_sets.is_some()
        {
            logger::info(&format!(
                "Game tuning: boosted pid={pid} (priority={priority_changed}, eco_qos_off={throttling_changed}, io_hi={}, p_cores={})",
                prev_io_prio.is_some(),
                if prev_cpu_sets.is_some() { p_core_ids.len() } else { 0 }
            ));
            Some(SavedProcessBoost {
                pid,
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

/// Temporarily sets NVIDIA DRS Power Management Mode to Prefer Maximum Performance without
/// overwriting the user's saved registry setting.
pub fn apply_nv_max_perf_ephemeral() -> Option<String> {
    if !crate::features::gpu_mux::read_status().is_dgpu_active() {
        return None;
    }
    let cur = gpu_oc::read_state().nv_power_mode;
    if cur.eq_ignore_ascii_case("max") {
        return None;
    }
    if gpu_oc::set_nv_power_mode_ephemeral("max").is_ok() {
        logger::info("Game tuning: NVIDIA PowerMizer -> max (ephemeral)");
        Some(cur)
    } else {
        None
    }
}

pub fn restore_nv_power_mode(prev_mode: &str) {
    if !crate::features::gpu_mux::read_status().is_dgpu_active() {
        return;
    }
    let _ = gpu_oc::set_nv_power_mode_ephemeral(prev_mode);
    logger::info(&format!(
        "Game tuning: restored NVIDIA PowerMizer -> {prev_mode}"
    ));
}

/// Prevents display dim/sleep during controller/wheel gameplay without interfering with the user's
/// standalone Keep-Awake toggle.
pub fn set_game_keep_awake(active: bool) -> bool {
    if active {
        if keep_awake::snapshot().active {
            return false;
        }
        win32::set_keep_awake_state(true, true);
        GAME_KEEP_AWAKE_ACTIVE.store(true, Ordering::SeqCst);
        true
    } else {
        if !GAME_KEEP_AWAKE_ACTIVE.swap(false, Ordering::SeqCst) {
            return false;
        }
        if !keep_awake::snapshot().active {
            win32::set_keep_awake_state(false, false);
        }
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
            let excluded = if game_pid > 4 { vec![game_pid] } else { Vec::new() };
            let rep = memory_trim::optimize_memory_with_exclusions(eff_tier, privileged, &excluded);
            logger::info(&format!(
                "Game tuning: launch memory trim tier={eff_tier} reclaimed={:.1} MiB trimmed={} skipped={} note={}",
                rep.reclaimed_mib, rep.trimmed_processes, rep.skipped_processes, rep.note
            ));
            on_done(rep);
        });
}

/// Returns P-core CPU Set IDs (`EfficiencyClass == max`) on hybrid CPUs, or empty on homogeneous CPUs.
fn collect_performance_cpu_sets() -> Vec<u32> {
    collect_cpu_sets_by_efficiency(true)
}

/// Returns non-P-core CPU Set IDs (`EfficiencyClass < max`) on hybrid CPUs (e.g. Intel Core Ultra
/// E-cores + LP-E cores), or an empty Vec on homogeneous CPUs.
fn collect_efficiency_cpu_sets() -> Vec<u32> {
    collect_cpu_sets_by_efficiency(false)
}

fn collect_cpu_sets_by_efficiency(want_p_cores: bool) -> Vec<u32> {
    use windows::Win32::System::SystemInformation::{
        CpuSetInformation, GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION,
    };

    let mut needed = 0u32;
    unsafe {
        let _ = GetSystemCpuSetInformation(None, 0, &mut needed, None, 0);
    }
    if needed == 0 {
        return Vec::new();
    }
    let cap = (needed as usize).div_ceil(size_of::<SYSTEM_CPU_SET_INFORMATION>());
    let mut buf = vec![SYSTEM_CPU_SET_INFORMATION::default(); cap.max(1)];
    let mut ret = 0u32;
    let ok = unsafe {
        GetSystemCpuSetInformation(
            Some(buf.as_mut_ptr()),
            (buf.len() * size_of::<SYSTEM_CPU_SET_INFORMATION>()) as u32,
            &mut ret,
            None,
            0,
        )
    };
    if !ok.as_bool() || ret == 0 {
        return Vec::new();
    }
    let count = (ret as usize) / size_of::<SYSTEM_CPU_SET_INFORMATION>();
    let mut min_eff = u8::MAX;
    let mut max_eff = 0u8;
    for entry in &buf[..count] {
        if entry.Type == CpuSetInformation {
            let cs = unsafe { entry.Anonymous.CpuSet };
            min_eff = min_eff.min(cs.EfficiencyClass);
            max_eff = max_eff.max(cs.EfficiencyClass);
        }
    }
    if min_eff >= max_eff {
        return Vec::new();
    }
    let mut ids = Vec::new();
    for entry in &buf[..count] {
        if entry.Type == CpuSetInformation {
            let cs = unsafe { entry.Anonymous.CpuSet };
            if (want_p_cores && cs.EfficiencyClass == max_eff)
                || (!want_p_cores && cs.EfficiencyClass < max_eff)
            {
                ids.push(cs.Id);
            }
        }
    }
    ids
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
    if active {
        if STANDBY_GUARD_ACTIVE.swap(true, Ordering::SeqCst) {
            return true;
        }
        if let Ok(mut stop) = STANDBY_GUARD_SIGNAL.0.lock() {
            *stop = false;
        }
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
                        let tier = if privileged { 2 } else { 1 };
                        let excluded = if game_pid > 4 { vec![game_pid] } else { Vec::new() };
                        let rep =
                            memory_trim::optimize_memory_with_exclusions(tier, privileged, &excluded);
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
        if !STANDBY_GUARD_ACTIVE.swap(false, Ordering::SeqCst) {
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

/// Collects PIDs of specific noisy Windows services ONLY when they run in a dedicated own-process
/// (`SERVICE_WIN32_OWN_PROCESS`), so shared `svchost.exe` hosts are never touched.
fn collect_own_service_pids(names: &[&str]) -> HashSet<u32> {
    let mut out = HashSet::new();
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return out;
        }
        for name in names {
            let wname = crate::native::sys_util::wide(name);
            let svc = OpenServiceW(scm, wname.as_ptr(), SERVICE_QUERY_STATUS);
            if svc.is_null() {
                continue;
            }
            let mut ssp: SERVICE_STATUS_PROCESS = zeroed();
            let mut needed = 0u32;
            let ok = QueryServiceStatusEx(
                svc,
                SC_STATUS_PROCESS_INFO,
                (&mut ssp as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
                size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut needed,
            );
            let _ = CloseServiceHandle(svc);
            if ok != 0
                && ssp.dwProcessId > 4
                && (ssp.dwServiceType & SERVICE_WIN32_OWN_PROCESS) != 0
            {
                out.insert(ssp.dwProcessId);
            }
        }
        let _ = CloseServiceHandle(scm);
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ThrottleClass {
    None,
    SystemMaintenance,
    UserBackground,
}

fn classify_throttle_target(
    exe_lower: &str,
    tier: u8,
    is_own_service_pid: bool,
    whitelisted_lower: &HashSet<String>,
) -> ThrottleClass {
    if tier == 0 || exe_lower.is_empty() {
        return ThrottleClass::None;
    }
    if whitelisted_lower.contains(exe_lower) {
        return ThrottleClass::None;
    }
    if is_own_service_pid {
        return ThrottleClass::SystemMaintenance;
    }
    if CRITICAL_EXCLUDED_EXES.contains(&exe_lower) {
        return ThrottleClass::None;
    }
    if TIER1_SYSTEM_BG_EXES.contains(&exe_lower) {
        return ThrottleClass::SystemMaintenance;
    }
    if tier >= 2 && TIER2_USER_BG_EXES.contains(&exe_lower) {
        return ThrottleClass::UserBackground;
    }
    ThrottleClass::None
}

fn nt_query_io_priority(h: *mut c_void) -> Option<u32> {
    const PROCESS_IO_PRIORITY: u32 = 33;
    type NtQueryInfoFn = unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32, *mut u32) -> i32;
    unsafe {
        let ntdll = GetModuleHandleW(crate::native::sys_util::wide("ntdll.dll").as_ptr());
        if ntdll.is_null() {
            return None;
        }
        let sym = GetProcAddress(ntdll, c"NtQueryInformationProcess".as_ptr().cast())?;
        let f: NtQueryInfoFn = std::mem::transmute(sym);
        let mut prio = 2u32;
        let mut ret = 0u32;
        if f(
            h,
            PROCESS_IO_PRIORITY,
            (&mut prio as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
            &mut ret,
        ) >= 0
        {
            Some(prio)
        } else {
            None
        }
    }
}

fn nt_set_io_priority(h: *mut c_void, prio: u32) -> bool {
    const PROCESS_IO_PRIORITY: u32 = 33;
    type NtSetInfoFn = unsafe extern "system" fn(*mut c_void, u32, *const c_void, u32) -> i32;
    unsafe {
        let ntdll = GetModuleHandleW(crate::native::sys_util::wide("ntdll.dll").as_ptr());
        if ntdll.is_null() {
            return false;
        }
        let Some(sym) = GetProcAddress(ntdll, c"NtSetInformationProcess".as_ptr().cast()) else {
            return false;
        };
        let f: NtSetInfoFn = std::mem::transmute(sym);
        f(
            h,
            PROCESS_IO_PRIORITY,
            (&prio as *const u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        ) >= 0
    }
}

fn get_process_cpu_sets(h_win: windows::Win32::Foundation::HANDLE) -> Option<Vec<u32>> {
    use windows::Win32::System::Threading::GetProcessDefaultCpuSets;
    let mut required = 0u32;
    unsafe {
        let _ = GetProcessDefaultCpuSets(h_win, None, &mut required);
        if required == 0 {
            return Some(Vec::new());
        }
        let mut buf = vec![0u32; required as usize];
        if GetProcessDefaultCpuSets(h_win, Some(&mut buf), &mut required).as_bool() {
            buf.truncate(required as usize);
            Some(buf)
        } else {
            None
        }
    }
}

fn query_process_basename(h: *mut c_void) -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Threading::{QueryFullProcessImageNameW, PROCESS_NAME_WIN32};

    let mut buf = vec![0u16; 260];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            HANDLE(h),
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
    };
    if !ok || len == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    full.rsplit(['\\', '/'])
        .next()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// Applies non-blocking, reversible multi-layer QoS throttling to noisy background/system processes
/// (EcoQoS + IgnoreTimerRes + CPU priority downgrade + Low Memory Priority + Low Disk I/O Priority
/// + soft E-core CPU Set affinity on hybrid CPUs).
///
/// - `tier == 0`: disabled.
/// - `tier == 1`: Windows maintenance/indexing/update/telemetry/cloud processes & own-process services.
/// - `tier == 2`: Tier 1 + heavy background user apps (browsers, IM, downloaders, IDEs).
pub fn apply_background_throttling(
    game_pid: u32,
    tier: u8,
    whitelisted_exes: &[String],
) -> Vec<SavedBgThrottle> {
    if tier == 0 {
        return Vec::new();
    }
    let self_pid = unsafe { GetCurrentProcessId() };
    let whitelisted_lower: HashSet<String> = whitelisted_exes
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    let own_svc_pids = collect_own_service_pids(THROTTLE_OWN_SERVICES);
    let e_core_ids = collect_efficiency_cpu_sets();

    let mut procs: Vec<(u32, u32, String)> = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return Vec::new();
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
                if len > 0 {
                    let exe = String::from_utf16_lossy(&pe.szExeFile[..len])
                        .trim()
                        .to_ascii_lowercase();
                    procs.push((pe.th32ProcessID, pe.th32ParentProcessID, exe));
                }
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }

    let game_parent_pid = procs
        .iter()
        .find(|&&(pid, _, _)| pid == game_pid)
        .map(|&(_, ppid, _)| ppid)
        .unwrap_or(0);

    let mut saved = Vec::new();
    for (pid, _, exe) in procs {
        if pid <= 4 || pid == self_pid || pid == game_pid || (game_parent_pid > 4 && pid == game_parent_pid) {
            continue;
        }
        let class = classify_throttle_target(&exe, tier, own_svc_pids.contains(&pid), &whitelisted_lower);
        if class == ThrottleClass::None {
            continue;
        }
        unsafe {
            let h = OpenProcess(
                PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            );
            if h.is_null() {
                continue;
            }
            let prev_priority = GetPriorityClass(h);
            let target_prio = match class {
                ThrottleClass::SystemMaintenance => IDLE_PRIORITY_CLASS,
                ThrottleClass::UserBackground => BELOW_NORMAL_PRIORITY_CLASS,
                ThrottleClass::None => NORMAL_PRIORITY_CLASS,
            };
            let priority_changed = matches!(
                prev_priority,
                NORMAL_PRIORITY_CLASS | ABOVE_NORMAL_PRIORITY_CLASS
            ) && SetPriorityClass(h, target_prio) != 0;

            let throttle_state = PROCESS_POWER_THROTTLING_STATE {
                Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                    | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
                StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                    | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            };
            let throttling_changed = SetProcessInformation(
                h,
                ProcessPowerThrottling,
                (&throttle_state as *const PROCESS_POWER_THROTTLING_STATE).cast::<c_void>(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            ) != 0;

            let target_mem = match class {
                ThrottleClass::SystemMaintenance => MEMORY_PRIORITY_VERY_LOW,
                _ => MEMORY_PRIORITY_LOW,
            };
            let mem_info = MEMORY_PRIORITY_INFORMATION {
                MemoryPriority: target_mem,
            };
            let prev_mem_prio = if SetProcessInformation(
                h,
                ProcessMemoryPriority,
                (&mem_info as *const MEMORY_PRIORITY_INFORMATION).cast::<c_void>(),
                size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
            ) != 0
            {
                Some(MEMORY_PRIORITY_NORMAL)
            } else {
                None
            };

            let target_io = match class {
                ThrottleClass::SystemMaintenance => 0u32, // IoPriorityVeryLow
                _ => 1u32,                                // IoPriorityLow
            };
            let prev_io_prio = match nt_query_io_priority(h) {
                Some(prev) if prev > target_io && nt_set_io_priority(h, target_io) => Some(prev),
                _ => None,
            };

            let prev_cpu_sets = if !e_core_ids.is_empty() {
                use windows::Win32::Foundation::HANDLE;
                use windows::Win32::System::Threading::SetProcessDefaultCpuSets;
                let h_win = HANDLE(h);
                let prev = get_process_cpu_sets(h_win).unwrap_or_default();
                if SetProcessDefaultCpuSets(h_win, Some(&e_core_ids)).as_bool() {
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
                || prev_mem_prio.is_some()
                || prev_io_prio.is_some()
                || prev_cpu_sets.is_some()
            {
                saved.push(SavedBgThrottle {
                    pid,
                    exe_name: exe,
                    prev_priority,
                    priority_changed,
                    throttling_changed,
                    prev_mem_prio,
                    prev_io_prio,
                    prev_cpu_sets,
                });
            }
        }
    }

    if !saved.is_empty() {
        logger::info(&format!(
            "Game tuning: throttled {} background processes (tier={tier}, e_cores={})",
            saved.len(),
            e_core_ids.len()
        ));
        if let Ok(mut g) = ACTIVE_BG_THROTTLES.lock() {
            g.extend(saved.iter().cloned());
        }
    }
    saved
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
            // Guard against PID reuse before restoring attributes.
            if let Some(cur_exe) = query_process_basename(h) {
                if !cur_exe.eq_ignore_ascii_case(&s.exe_name) {
                    CloseHandle(h);
                    continue;
                }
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
        let tid = WIN_LOCK_TID.load(Ordering::SeqCst);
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
    if !base.bg_throttled.is_empty() {
        restore_background_throttles(&base.bg_throttled);
    }
    if let Some(ref pb) = base.proc_boost {
        restore_process_boost(pb);
    }
    if let Some(ref nv) = base.prev_nv_power_mode {
        restore_nv_power_mode(nv);
    }
    if let Some(ref guid) = base.prev_power_scheme_guid {
        restore_ac_perf_plan(guid);
    }
}

/// Ensures no global timer resolution, Win-key hook, keep-awake flag, standby guard, toast
/// suppression, or throttled background process lingers on app shutdown.
pub fn cleanup_all() {
    set_game_win_key_lock(false, 0);
    set_game_keep_awake(false);
    set_suppress_notifications(false);
    set_standby_guard(false, 0);
    set_high_res_timer(false);
    let leftover = ACTIVE_BG_THROTTLES
        .lock()
        .ok()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default();
    if !leftover.is_empty() {
        restore_background_throttles(&leftover);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_boost_ignores_system_pids() {
        assert!(apply_process_boost(0, true, true).is_none());
        assert!(apply_process_boost(4, true, true).is_none());
    }

    #[test]
    fn high_res_timer_roundtrips_cleanly() {
        assert!(set_high_res_timer(true));
        assert!(TIMER_RES_ACTIVE.load(Ordering::SeqCst));
        assert!(set_high_res_timer(false));
        assert!(!TIMER_RES_ACTIVE.load(Ordering::SeqCst));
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
}
