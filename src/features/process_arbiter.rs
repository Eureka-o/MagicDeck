//! Central lease-based arbiter for process-level QoS and CPU Set affinity.
//!
//! Priority order (highest wins, never fights):
//! `GameBoost (never throttled) > GameThrottle (Tier 1/2 E-core + EcoQoS + Priority + MemPrio + IoPrio)`.

use crate::maintenance::logger;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::sync::{Mutex, OnceLock};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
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
    GetCurrentProcessId, GetPriorityClass, OpenProcess, ProcessMemoryPriority,
    ProcessPowerThrottling, SetPriorityClass, SetProcessInformation, ABOVE_NORMAL_PRIORITY_CLASS,
    BELOW_NORMAL_PRIORITY_CLASS, IDLE_PRIORITY_CLASS, MEMORY_PRIORITY_INFORMATION,
    MEMORY_PRIORITY_LOW, MEMORY_PRIORITY_VERY_LOW, NORMAL_PRIORITY_CLASS,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_SET_LIMITED_INFORMATION,
};

/// Critical OS, compositor, audio, voice, GPU driver, and anti-cheat processes that must NEVER be
/// throttled in any tier.
pub(crate) const CRITICAL_EXCLUDED_EXES: &[&str] = &[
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
    "gamebar.exe",
    "gamebarftserver.exe",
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
pub(crate) const TIER1_SYSTEM_BG_EXES: &[&str] = &[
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
pub(crate) const TIER2_USER_BG_EXES: &[&str] = &[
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
pub(crate) const THROTTLE_OWN_SERVICES: &[&str] = &[
    "WSearch",
    "DiagTrack",
    "SysMain",
    "UsoSvc",
    "wuauserv",
    "DoSvc",
    "BITS",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ThrottleClass {
    None,
    SystemMaintenance,
    UserBackground,
}

pub(crate) fn classify_throttle_target(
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

#[derive(Clone, Debug, Default)]
struct ProcessEntry {
    exe_name: String,
    orig_priority: Option<u32>,
    orig_throttling_applied: bool,
    orig_mem_prio: Option<u32>,
    orig_io_prio: Option<u32>,
    orig_cpu_sets: Option<Vec<u32>>,
    game_throttle_class: Option<ThrottleClass>,
}

#[derive(Default)]
struct ArbiterState {
    entries: HashMap<u32, ProcessEntry>,
    game_throttle_tier: u8,
    game_pid: u32,
}

fn arbiter() -> &'static Mutex<ArbiterState> {
    static STATE: OnceLock<Mutex<ArbiterState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(ArbiterState::default()))
}

#[derive(Default)]
struct ThrottleApplyDelta {
    changed: bool,
    orig_priority: Option<u32>,
    orig_throttling_applied: bool,
    orig_mem_prio: Option<u32>,
    orig_io_prio: Option<u32>,
    orig_cpu_sets: Option<Vec<u32>>,
}

trait ProcessOps {
    /// Restores CPU sets without touching priority/EcoQoS/mem/io.
    /// Returns `true` if restored or if the original process has already exited/been reused;
    /// returns `false` on transient errors or unverifiable identity so callers can retry.
    fn restore_cpu_sets(&mut self, pid: u32, exe_name: &str, orig_cpu_sets: &[u32]) -> bool;

    /// Applies game throttling for `class`, capturing original baselines only for fields marked
    /// as not yet captured (`need_orig_cpu_sets`, `capture_mem_prio`, `capture_io_prio`).
    fn apply_game_throttle(
        &mut self,
        pid: u32,
        exe_name: &str,
        class: ThrottleClass,
        e_core_ids: &[u32],
        need_orig_cpu_sets: bool,
        capture_mem_prio: bool,
        capture_io_prio: bool,
    ) -> ThrottleApplyDelta;

    /// Restores priority/EcoQoS/mem/io and `entry.orig_cpu_sets` when present.
    /// Returns `true` only on confirmed restore or confirmed exit/PID-reuse mismatch.
    fn restore_game_throttle(&mut self, pid: u32, entry: &ProcessEntry) -> bool;
}

struct LiveProcessOps;

impl ProcessOps for LiveProcessOps {
    fn restore_cpu_sets(&mut self, pid: u32, exe_name: &str, orig_cpu_sets: &[u32]) -> bool {
        use windows::Win32::Foundation::{CloseHandle as WinCloseHandle, ERROR_INVALID_PARAMETER};
        use windows::Win32::System::Threading::{
            OpenProcess as WinOpenProcess, SetProcessDefaultCpuSets,
            PROCESS_QUERY_LIMITED_INFORMATION as WIN_QUERY,
            PROCESS_SET_LIMITED_INFORMATION as WIN_SET_LIMITED,
        };
        let h_win = match unsafe { WinOpenProcess(WIN_QUERY | WIN_SET_LIMITED, false, pid) } {
            Ok(h) => h,
            Err(e) => return e.code() == ERROR_INVALID_PARAMETER.to_hresult(),
        };
        let ok = match query_process_basename(h_win.0) {
            Some(cur) if cur.eq_ignore_ascii_case(exe_name) => {
                if orig_cpu_sets.is_empty() {
                    unsafe { SetProcessDefaultCpuSets(h_win, None) }.as_bool()
                } else {
                    unsafe { SetProcessDefaultCpuSets(h_win, Some(orig_cpu_sets)) }.as_bool()
                }
            }
            // PID was reused by a different executable; original process is already gone.
            Some(_) => true,
            // Cannot verify identity; fail closed and keep entry for retry.
            None => false,
        };
        unsafe {
            let _ = WinCloseHandle(h_win);
        }
        ok
    }

    fn apply_game_throttle(
        &mut self,
        pid: u32,
        exe_name: &str,
        class: ThrottleClass,
        e_core_ids: &[u32],
        need_orig_cpu_sets: bool,
        capture_mem_prio: bool,
        capture_io_prio: bool,
    ) -> ThrottleApplyDelta {
        let mut delta = ThrottleApplyDelta::default();
        if pid <= 4 || class == ThrottleClass::None {
            return delta;
        }
        unsafe {
            let h = OpenProcess(
                PROCESS_SET_INFORMATION
                    | PROCESS_SET_LIMITED_INFORMATION
                    | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            );
            if h.is_null() {
                return delta;
            }
            let Some(cur) = query_process_basename(h) else {
                CloseHandle(h);
                return delta;
            };
            if !cur.eq_ignore_ascii_case(exe_name) {
                CloseHandle(h);
                return delta;
            }

            let prev_priority = GetPriorityClass(h);
            let target_prio = match class {
                ThrottleClass::SystemMaintenance => IDLE_PRIORITY_CLASS,
                ThrottleClass::UserBackground => BELOW_NORMAL_PRIORITY_CLASS,
                ThrottleClass::None => NORMAL_PRIORITY_CLASS,
            };
            if matches!(
                prev_priority,
                NORMAL_PRIORITY_CLASS | ABOVE_NORMAL_PRIORITY_CLASS | BELOW_NORMAL_PRIORITY_CLASS
            ) && prev_priority != target_prio
                && SetPriorityClass(h, target_prio) != 0
            {
                delta.orig_priority = Some(prev_priority);
                delta.changed = true;
            }

            let throttle_state = PROCESS_POWER_THROTTLING_STATE {
                Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                    | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
                StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                    | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            };
            if SetProcessInformation(
                h,
                ProcessPowerThrottling,
                (&throttle_state as *const PROCESS_POWER_THROTTLING_STATE).cast::<c_void>(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            ) != 0
            {
                delta.orig_throttling_applied = true;
                delta.changed = true;
            }

            let target_mem = match class {
                ThrottleClass::SystemMaintenance => MEMORY_PRIORITY_VERY_LOW,
                _ => MEMORY_PRIORITY_LOW,
            };
            // Always query live memory priority before modifying; never assume MEMORY_PRIORITY_NORMAL.
            if capture_mem_prio {
                if let Some(prev_mem) = query_process_memory_priority(h) {
                    if prev_mem > target_mem {
                        let mem_info = MEMORY_PRIORITY_INFORMATION {
                            MemoryPriority: target_mem,
                        };
                        if SetProcessInformation(
                            h,
                            ProcessMemoryPriority,
                            (&mem_info as *const MEMORY_PRIORITY_INFORMATION).cast::<c_void>(),
                            size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
                        ) != 0
                        {
                            delta.orig_mem_prio = Some(prev_mem);
                            delta.changed = true;
                        }
                    }
                }
            }

            let target_io = match class {
                ThrottleClass::SystemMaintenance => 0u32, // IoPriorityVeryLow
                _ => 1u32,                                // IoPriorityLow
            };
            if capture_io_prio {
                if let Some(prev_io) = nt_query_io_priority(h) {
                    if prev_io > target_io && nt_set_io_priority(h, target_io) {
                        delta.orig_io_prio = Some(prev_io);
                        delta.changed = true;
                    }
                }
            }

            if !e_core_ids.is_empty() {
                use windows::Win32::Foundation::HANDLE;
                use windows::Win32::System::Threading::SetProcessDefaultCpuSets;
                let h_win = HANDLE(h);
                let orig = if need_orig_cpu_sets {
                    get_process_cpu_sets(h_win)
                } else {
                    None
                };
                if (!need_orig_cpu_sets || orig.is_some())
                    && SetProcessDefaultCpuSets(h_win, Some(e_core_ids)).as_bool()
                {
                    delta.orig_cpu_sets = orig;
                    delta.changed = true;
                }
            }

            CloseHandle(h);
        }
        delta
    }

    fn restore_game_throttle(&mut self, pid: u32, entry: &ProcessEntry) -> bool {
        if pid <= 4 {
            return true;
        }
        let needs_full = entry.orig_priority.is_some()
            || entry.orig_throttling_applied
            || entry.orig_mem_prio.is_some()
            || entry.orig_io_prio.is_some();
        let cpu_target = entry.orig_cpu_sets.as_deref();

        if needs_full {
            unsafe {
                let h = OpenProcess(
                    PROCESS_SET_INFORMATION
                        | PROCESS_SET_LIMITED_INFORMATION
                        | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    pid,
                );
                if !h.is_null() {
                    let Some(cur) = query_process_basename(h) else {
                        CloseHandle(h);
                        return false;
                    };
                    if !cur.eq_ignore_ascii_case(&entry.exe_name) {
                        CloseHandle(h);
                        return true;
                    }
                    let mut ok = true;
                    if let Some(prev_prio) = entry.orig_priority {
                        if prev_prio != 0 {
                            ok &= SetPriorityClass(h, prev_prio) != 0;
                        }
                    }
                    if entry.orig_throttling_applied {
                        // Windows GetProcessInformation does not support ProcessPowerThrottling,
                        // so (0, 0) returns throttling control to the OS default.
                        let clear = PROCESS_POWER_THROTTLING_STATE {
                            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                            ControlMask: 0,
                            StateMask: 0,
                        };
                        ok &= SetProcessInformation(
                            h,
                            ProcessPowerThrottling,
                            (&clear as *const PROCESS_POWER_THROTTLING_STATE).cast::<c_void>(),
                            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
                        ) != 0;
                    }
                    if let Some(prev_mem) = entry.orig_mem_prio {
                        let mem_info = MEMORY_PRIORITY_INFORMATION {
                            MemoryPriority: prev_mem,
                        };
                        ok &= SetProcessInformation(
                            h,
                            ProcessMemoryPriority,
                            (&mem_info as *const MEMORY_PRIORITY_INFORMATION).cast::<c_void>(),
                            size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
                        ) != 0;
                    }
                    if let Some(prev_io) = entry.orig_io_prio {
                        ok &= nt_set_io_priority(h, prev_io);
                    }
                    if let Some(target_sets) = cpu_target {
                        use windows::Win32::Foundation::HANDLE;
                        use windows::Win32::System::Threading::SetProcessDefaultCpuSets;
                        let h_win = HANDLE(h);
                        ok &= if target_sets.is_empty() {
                            SetProcessDefaultCpuSets(h_win, None).as_bool()
                        } else {
                            SetProcessDefaultCpuSets(h_win, Some(target_sets)).as_bool()
                        };
                    }
                    CloseHandle(h);
                    return ok;
                }
                if windows_sys::Win32::Foundation::GetLastError()
                    == windows::Win32::Foundation::ERROR_INVALID_PARAMETER.0
                {
                    return true;
                }
            }
            // Full access unavailable on an existing process; attempt CPU sets best-effort and retain for retry.
            if let Some(target_sets) = cpu_target {
                let _ = self.restore_cpu_sets(pid, &entry.exe_name, target_sets);
            }
            return false;
        }
        // Only CPU sets need restoring.
        match cpu_target {
            Some(target_sets) => self.restore_cpu_sets(pid, &entry.exe_name, target_sets),
            None => true,
        }
    }
}

fn release_game_leases_locked(state: &mut ArbiterState, ops: &mut impl ProcessOps) -> usize {
    state.game_throttle_tier = 0;
    state.game_pid = 0;

    let pids: Vec<u32> = state
        .entries
        .iter()
        .filter_map(|(&pid, e)| e.game_throttle_class.is_some().then_some(pid))
        .collect();
    let mut restored = 0usize;
    for pid in pids {
        let Some(entry) = state.entries.get(&pid).cloned() else {
            continue;
        };
        if !ops.restore_game_throttle(pid, &entry) {
            // Transient failure on a live matching process; retain entry to retry.
            continue;
        }
        restored += 1;
        state.entries.remove(&pid);
    }
    restored
}

#[allow(clippy::too_many_arguments)]
fn reconcile_game_throttles(
    state: &mut ArbiterState,
    game_pid: u32,
    tier: u8,
    whitelisted_exes: &[String],
    procs: &[(u32, u32, String)],
    own_svc_pids: &HashSet<u32>,
    self_pid: u32,
    e_core_ids: &[u32],
    ops: &mut impl ProcessOps,
) -> usize {
    let eff_tier = tier.min(2);
    if eff_tier == 0 {
        release_game_leases_locked(state, ops);
        return 0;
    }

    let whitelisted_lower: HashSet<String> = whitelisted_exes
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let game_tree = collect_process_tree_pids(game_pid, procs);
    let proc_map: HashMap<u32, &str> = procs
        .iter()
        .map(|(pid, _, exe)| (*pid, exe.as_str()))
        .collect();

    state.game_throttle_tier = eff_tier;
    state.game_pid = game_pid;

    // 1. Prune exited/PID-reused entries and release entries no longer eligible under new tier/tree/whitelist.
    let existing_pids: Vec<u32> = state.entries.keys().copied().collect();
    for pid in existing_pids {
        let Some(entry) = state.entries.get(&pid).cloned() else {
            continue;
        };
        let Some(&live_exe) = proc_map.get(&pid) else {
            state.entries.remove(&pid);
            continue;
        };
        if !live_exe.eq_ignore_ascii_case(&entry.exe_name) {
            state.entries.remove(&pid);
            continue;
        }
        if entry.game_throttle_class.is_none() {
            continue;
        }
        let still_eligible = pid > 4
            && pid != self_pid
            && !game_tree.contains(&pid)
            && classify_throttle_target(
                live_exe,
                eff_tier,
                own_svc_pids.contains(&pid),
                &whitelisted_lower,
            ) != ThrottleClass::None;
        if !still_eligible {
            if !ops.restore_game_throttle(pid, &entry) {
                // Transient failure on a live matching process; retain entry to retry.
                continue;
            }
            state.entries.remove(&pid);
        }
    }

    // 2. Apply or update eligible processes without overwriting already-captured baselines.
    for (pid, _, exe) in procs {
        let pid = *pid;
        if pid <= 4 || pid == self_pid || game_tree.contains(&pid) {
            continue;
        }
        let class = classify_throttle_target(
            exe,
            eff_tier,
            own_svc_pids.contains(&pid),
            &whitelisted_lower,
        );
        if class == ThrottleClass::None {
            continue;
        }
        let (same_class, need_orig_cpu_sets, capture_mem_prio, capture_io_prio) =
            match state.entries.get(&pid) {
                Some(e) => (
                    e.game_throttle_class == Some(class),
                    e.orig_cpu_sets.is_none(),
                    e.orig_mem_prio.is_none(),
                    e.orig_io_prio.is_none(),
                ),
                None => (false, true, true, true),
            };
        if same_class {
            continue;
        }
        let delta = ops.apply_game_throttle(
            pid,
            exe,
            class,
            e_core_ids,
            need_orig_cpu_sets,
            capture_mem_prio,
            capture_io_prio,
        );
        if delta.changed {
            let entry = state.entries.entry(pid).or_insert_with(|| ProcessEntry {
                exe_name: exe.clone(),
                ..Default::default()
            });
            entry.exe_name.clone_from(exe);
            if entry.orig_priority.is_none() {
                entry.orig_priority = delta.orig_priority;
            }
            entry.orig_throttling_applied |= delta.orig_throttling_applied;
            if entry.orig_mem_prio.is_none() {
                entry.orig_mem_prio = delta.orig_mem_prio;
            }
            if entry.orig_io_prio.is_none() {
                entry.orig_io_prio = delta.orig_io_prio;
            }
            if entry.orig_cpu_sets.is_none() {
                entry.orig_cpu_sets = delta.orig_cpu_sets;
            }
            entry.game_throttle_class = Some(class);
        }
    }

    state
        .entries
        .values()
        .filter(|e| e.game_throttle_class.is_some())
        .count()
}

/// Collects `root_pid`, its direct parent (`ppid > 4`), and all descendant child PIDs (cycle-safe BFS).
pub fn collect_process_tree_pids(root_pid: u32, procs: &[(u32, u32, String)]) -> HashSet<u32> {
    let mut out = HashSet::new();
    if root_pid <= 4 {
        return out;
    }
    out.insert(root_pid);

    if let Some(&(_, ppid, _)) = procs.iter().find(|&&(pid, _, _)| pid == root_pid) {
        if ppid > 4 {
            out.insert(ppid);
        }
    }

    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for &(pid, ppid, _) in procs {
        if pid > 4 && ppid > 4 {
            children.entry(ppid).or_default().push(pid);
        }
    }
    let mut queue = VecDeque::new();
    queue.push_back(root_pid);
    while let Some(cur) = queue.pop_front() {
        if let Some(kids) = children.get(&cur) {
            for &kid in kids {
                if out.insert(kid) {
                    queue.push_back(kid);
                }
            }
        }
    }
    out
}

/// Live Toolhelp snapshot variant of `collect_process_tree_pids`.
pub fn collect_process_tree_pids_live(root_pid: u32) -> Vec<u32> {
    if root_pid <= 4 {
        return Vec::new();
    }
    let procs = snapshot_processes();
    collect_process_tree_pids(root_pid, &procs)
        .into_iter()
        .collect()
}

/// Applies, live-updates, rescans, or disables game background throttling.
/// Returns count of currently throttled processes.
pub fn apply_game_throttles(game_pid: u32, tier: u8, whitelisted_exes: &[String]) -> usize {
    if tier == 0 {
        release_game_throttles();
        return 0;
    }
    let procs = snapshot_processes();
    let own_svc_pids = collect_own_service_pids(THROTTLE_OWN_SERVICES);
    let e_core_ids = collect_efficiency_cpu_sets();
    let self_pid = unsafe { GetCurrentProcessId() };
    let mut ops = LiveProcessOps;
    let count = {
        let mut state = arbiter().lock().unwrap_or_else(|e| e.into_inner());
        reconcile_game_throttles(
            &mut state,
            game_pid,
            tier,
            whitelisted_exes,
            &procs,
            &own_svc_pids,
            self_pid,
            &e_core_ids,
            &mut ops,
        )
    };
    if count > 0 {
        logger::info(&format!(
            "Process arbiter: game throttles active={count} (tier={}, pid={game_pid}, e_cores={})",
            tier.min(2),
            e_core_ids.len()
        ));
    }
    count
}

/// Releases all `GameThrottle` leases.
pub fn release_game_throttles() {
    let mut ops = LiveProcessOps;
    let restored = {
        let mut state = arbiter().lock().unwrap_or_else(|e| e.into_inner());
        release_game_leases_locked(&mut state, &mut ops)
    };
    if restored > 0 {
        logger::info(&format!(
            "Process arbiter: released {restored} game-throttled processes"
        ));
    }
}

pub fn active_game_throttle_count() -> usize {
    arbiter()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries
        .values()
        .filter(|e| e.game_throttle_class.is_some())
        .count()
}

pub fn current_game_throttle_tier() -> u8 {
    arbiter()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .game_throttle_tier
}

pub fn cleanup_all_game_leases() {
    release_game_throttles();
}

/// Returns PIDs protected by the currently active game session / throttle tree.
pub fn active_game_protected_pids() -> Vec<u32> {
    let arbiter_pid = arbiter()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .game_pid;
    let session_pid = crate::features::app_profiles::active_game_pid().unwrap_or(0);
    let root_pid = if arbiter_pid > 4 {
        arbiter_pid
    } else {
        session_pid
    };
    if root_pid <= 4 {
        return Vec::new();
    }
    let mut pids = collect_process_tree_pids_live(root_pid);
    if session_pid > 4 && session_pid != root_pid {
        for p in collect_process_tree_pids_live(session_pid) {
            if !pids.contains(&p) {
                pids.push(p);
            }
        }
    }
    if pids.is_empty() {
        pids.push(root_pid);
    }
    pids
}

pub(crate) fn snapshot_processes() -> Vec<(u32, u32, String)> {
    let mut procs = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return procs;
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
    procs
}

/// Collects PIDs of specific noisy Windows services ONLY when they run in a dedicated own-process
/// (`SERVICE_WIN32_OWN_PROCESS`), so shared `svchost.exe` hosts are never touched.
pub(crate) fn collect_own_service_pids(names: &[&str]) -> HashSet<u32> {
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

/// Returns P-core CPU Set IDs (`EfficiencyClass == max`) on hybrid CPUs, or empty on homogeneous CPUs.
pub(crate) fn collect_performance_cpu_sets() -> Vec<u32> {
    collect_cpu_sets_by_efficiency(true)
}

/// Returns non-P-core CPU Set IDs (`EfficiencyClass < max`) on hybrid CPUs (e.g. Intel Core Ultra
/// E-cores + LP-E cores), or an empty Vec on homogeneous CPUs.
pub(crate) fn collect_efficiency_cpu_sets() -> Vec<u32> {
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

/// Queries live `ProcessMemoryPriority` via dynamic `kernel32!GetProcessInformation`.
pub(crate) fn query_process_memory_priority(h: *mut c_void) -> Option<u32> {
    type GetProcessInformationFn =
        unsafe extern "system" fn(*mut c_void, i32, *mut c_void, u32) -> i32;
    unsafe {
        let k32 = GetModuleHandleW(crate::native::sys_util::wide("kernel32.dll").as_ptr());
        if k32.is_null() {
            return None;
        }
        let sym = GetProcAddress(k32, c"GetProcessInformation".as_ptr().cast())?;
        let f: GetProcessInformationFn = std::mem::transmute(sym);
        let mut info = MEMORY_PRIORITY_INFORMATION { MemoryPriority: 0 };
        if f(
            h,
            ProcessMemoryPriority,
            (&mut info as *mut MEMORY_PRIORITY_INFORMATION).cast::<c_void>(),
            size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
        ) != 0
        {
            Some(info.MemoryPriority)
        } else {
            None
        }
    }
}

pub(crate) fn nt_query_io_priority(h: *mut c_void) -> Option<u32> {
    const PROCESS_IO_PRIORITY: u32 = 33;
    type NtQueryInfoFn =
        unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32, *mut u32) -> i32;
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

pub(crate) fn nt_set_io_priority(h: *mut c_void, prio: u32) -> bool {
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

pub(crate) fn get_process_cpu_sets(h_win: windows::Win32::Foundation::HANDLE) -> Option<Vec<u32>> {
    use windows::Win32::System::Threading::GetProcessDefaultCpuSets;
    let mut required = 0u32;
    unsafe {
        let ok = GetProcessDefaultCpuSets(h_win, None, &mut required);
        if required == 0 {
            return ok.as_bool().then(Vec::new);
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

pub(crate) fn query_process_basename(h: *mut c_void) -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE};
    use windows::Win32::System::Threading::{QueryFullProcessImageNameW, PROCESS_NAME_WIN32};

    for cap in [1024usize, 4096usize] {
        let mut buf = vec![0u16; cap];
        let mut len = buf.len() as u32;
        match unsafe {
            QueryFullProcessImageNameW(
                HANDLE(h),
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        } {
            Ok(()) if len > 0 => {
                let full = String::from_utf16_lossy(&buf[..len as usize]);
                return full
                    .rsplit(['\\', '/'])
                    .next()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty());
            }
            Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => continue,
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockOps {
        cpu_sets: HashMap<u32, Vec<u32>>,
        throttled: HashMap<u32, ThrottleClass>,
        cpu_set_writes: Vec<(u32, Vec<u32>)>,
        restores: Vec<(u32, Option<Vec<u32>>)>,
        fail_restore_game: HashSet<u32>,
    }

    impl ProcessOps for MockOps {
        fn restore_cpu_sets(&mut self, pid: u32, _exe_name: &str, orig_cpu_sets: &[u32]) -> bool {
            self.cpu_sets.insert(pid, orig_cpu_sets.to_vec());
            self.restores.push((pid, Some(orig_cpu_sets.to_vec())));
            true
        }

        fn apply_game_throttle(
            &mut self,
            pid: u32,
            _exe_name: &str,
            class: ThrottleClass,
            e_core_ids: &[u32],
            need_orig_cpu_sets: bool,
            capture_mem_prio: bool,
            capture_io_prio: bool,
        ) -> ThrottleApplyDelta {
            let orig_cpu_sets = if need_orig_cpu_sets {
                Some(self.cpu_sets.get(&pid).cloned().unwrap_or_default())
            } else {
                None
            };
            self.cpu_sets.insert(pid, e_core_ids.to_vec());
            self.cpu_set_writes.push((pid, e_core_ids.to_vec()));
            self.throttled.insert(pid, class);
            ThrottleApplyDelta {
                changed: true,
                orig_priority: Some(NORMAL_PRIORITY_CLASS),
                orig_throttling_applied: true,
                orig_mem_prio: capture_mem_prio.then_some(5),
                orig_io_prio: capture_io_prio.then_some(2),
                orig_cpu_sets,
            }
        }

        fn restore_game_throttle(&mut self, pid: u32, entry: &ProcessEntry) -> bool {
            if self.fail_restore_game.contains(&pid) {
                return false;
            }
            self.throttled.remove(&pid);
            let target = entry.orig_cpu_sets.clone();
            if let Some(ref sets) = target {
                self.cpu_sets.insert(pid, sets.clone());
            }
            self.restores.push((pid, target));
            true
        }
    }

    #[test]
    fn collect_process_tree_includes_parent_root_descendants_and_handles_cycles() {
        let procs = vec![
            (100, 4, "explorer.exe".into()),
            (200, 100, "launcher.exe".into()),
            (250, 200, "sibling.exe".into()),
            (300, 200, "game.exe".into()),
            (400, 300, "game_audio.exe".into()),
            (500, 400, "anti_cheat_worker.exe".into()),
            // Synthetic cycle pointing back to game root.
            (300, 500, "game.exe".into()),
        ];
        // Test tree rooted at 300 without duplicate root entry first.
        let tree = collect_process_tree_pids(300, &procs[..6]);
        assert!(tree.contains(&200)); // direct parent
        assert!(tree.contains(&300)); // root
        assert!(tree.contains(&400)); // child
        assert!(tree.contains(&500)); // grandchild
        assert!(!tree.contains(&100)); // grandparent excluded
        assert!(!tree.contains(&250)); // sibling excluded

        // Cycle safety: 500 -> 600 -> 500
        let cyclic = vec![
            (500, 4, "game.exe".into()),
            (600, 500, "child_a.exe".into()),
            (700, 600, "child_b.exe".into()),
            (500, 700, "game.exe".into()),
        ];
        let cyclic_tree = collect_process_tree_pids(500, &cyclic);
        assert_eq!(cyclic_tree.len(), 3);
        assert!(cyclic_tree.contains(&500));
        assert!(cyclic_tree.contains(&600));
        assert!(cyclic_tree.contains(&700));
        assert!(collect_process_tree_pids(4, &procs).is_empty());
    }

    #[test]
    fn live_tier_switch_1_to_2_to_1_to_0() {
        let e_cores = [8u32, 9u32];
        let procs = vec![
            (500, 4, "searchindexer.exe".into()),
            (600, 4, "chrome.exe".into()),
            (700, 4, "game.exe".into()),
        ];
        let empty_svc = HashSet::new();
        let mut state = ArbiterState::default();
        let mut ops = MockOps::default();

        assert_eq!(
            reconcile_game_throttles(
                &mut state,
                700,
                1,
                &[],
                &procs,
                &empty_svc,
                999,
                &e_cores,
                &mut ops
            ),
            1
        );
        assert!(ops.throttled.contains_key(&500));
        assert!(!ops.throttled.contains_key(&600));

        // Upgrade 1 -> 2 adds chrome.exe.
        assert_eq!(
            reconcile_game_throttles(
                &mut state,
                700,
                2,
                &[],
                &procs,
                &empty_svc,
                999,
                &e_cores,
                &mut ops
            ),
            2
        );
        assert_eq!(
            ops.throttled.get(&600),
            Some(&ThrottleClass::UserBackground)
        );

        // Downgrade 2 -> 1 restores chrome.exe while keeping searchindexer.exe throttled.
        assert_eq!(
            reconcile_game_throttles(
                &mut state,
                700,
                1,
                &[],
                &procs,
                &empty_svc,
                999,
                &e_cores,
                &mut ops
            ),
            1
        );
        assert!(ops.throttled.contains_key(&500));
        assert!(!ops.throttled.contains_key(&600));
        assert!(!state.entries.contains_key(&600));

        // Disable 1 -> 0 releases everything.
        ops.restores.clear();
        assert_eq!(
            reconcile_game_throttles(
                &mut state,
                700,
                0,
                &[],
                &procs,
                &empty_svc,
                999,
                &e_cores,
                &mut ops
            ),
            0
        );
        assert!(ops.throttled.is_empty());
        assert!(state.entries.is_empty());
        assert_eq!(ops.restores.len(), 1);
        assert_eq!(ops.restores[0].0, 500);
    }

    #[test]
    fn release_game_leases_retains_entry_on_transient_restore_failure() {
        let mut state = ArbiterState::default();
        let mut ops = MockOps::default();
        state.entries.insert(
            500,
            ProcessEntry {
                exe_name: "searchindexer.exe".into(),
                orig_priority: Some(NORMAL_PRIORITY_CLASS),
                game_throttle_class: Some(ThrottleClass::SystemMaintenance),
                ..Default::default()
            },
        );
        ops.fail_restore_game.insert(500);
        assert_eq!(release_game_leases_locked(&mut state, &mut ops), 0);
        assert!(state.entries.contains_key(&500));

        ops.fail_restore_game.clear();
        assert_eq!(release_game_leases_locked(&mut state, &mut ops), 1);
        assert!(!state.entries.contains_key(&500));
    }
}
