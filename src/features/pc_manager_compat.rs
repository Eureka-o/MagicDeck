use crate::native::registry::{self, H_SUPER_KEY};
use serde::Serialize;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PcManagerCompatState {
    /// "full" (default H-Super full control) | "auto" (yield when PC Manager is running) | "yield" (always yield Fn/OSD)
    pub mode: String,
    pub pc_manager_running: bool,
    pub currently_yielding: bool,
    pub oem: OemStatus,
}

const KNOWN_OEM_PROCESSES: &[&str] = &[
    "mbamainservice.exe",
    "pcmanagermainservice.exe",
    "mbaprocesswatcher.exe",
    "hwpccoreservice.exe",
    "osdserver.exe",
    "osdservice.exe",
    "startosdserver.exe",
    "osd_daemon.exe",
    "hwosd.exe",
    "matebookservice.exe",
    "huntercampservice.exe",
    "hnbasicservice.exe",
    "hnservicemonitor.exe",
    "pcmanager.exe",
    "honorpcmanager.exe",
    "huaweipcmanager.exe",
    "hicenter.exe",
];

const KNOWN_OEM_OSD_PROCESSES: &[&str] = &[
    "osd_daemon.exe",
    "osdserver.exe",
    "osdservice.exe",
    "startosdserver.exe",
    "hwosd.exe",
];

const KNOWN_OEM_UPDATE_PROCESSES: &[&str] = &[
    "hnupdateservice.exe",
    "hncheckupdateui.exe",
    "hnupdateclient.exe",
];

pub fn normalize_mode(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "full" => Ok("full"),
        "auto" => Ok("auto"),
        "yield" => Ok("yield"),
        _ => Err(format!("Unknown PC Manager compatibility mode: {raw}")),
    }
}

pub fn read_mode() -> String {
    registry::read_hkcu_string(H_SUPER_KEY, "App.PcManagerCompat")
        .and_then(|s| normalize_mode(&s).ok().map(str::to_string))
        .unwrap_or_else(|| "full".to_string())
}

pub fn set_mode(mode: &str) -> Result<String, String> {
    let canonical = normalize_mode(mode)?;
    registry::write_hkcu_string(H_SUPER_KEY, "App.PcManagerCompat", Some(canonical))?;
    Ok(canonical.to_string())
}

pub fn is_known_oem_process_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    KNOWN_OEM_PROCESSES.iter().any(|&p| p == lower)
}

// Share observations from a full status read with the short hotkey cache.
// The actual takeover/compatibility audit (oem_status) still reads freshly.
static PROCESS_RUNNING_CACHE: OnceLock<Mutex<(bool, Option<Instant>)>> = OnceLock::new();

fn remember_process_observation(names: &[String]) -> bool {
    let running = names.iter().any(|name| is_known_oem_process_name(name));
    // A real process snapshot always includes at least this process.
    // Do not cache a failed/empty observation as "not running".
    if !names.is_empty() {
        let lock = PROCESS_RUNNING_CACHE.get_or_init(|| Mutex::new((false, None)));
        if let Ok(mut guard) = lock.lock() {
            *guard = (running, Some(Instant::now()));
        }
    }
    running
}

/// Checks if any HONOR/HUAWEI PC Manager or OEM OSD process is currently running (cached 15s).
pub fn is_pc_manager_running() -> bool {
    let lock = PROCESS_RUNNING_CACHE.get_or_init(|| Mutex::new((false, None)));
    if let Ok(guard) = lock.lock() {
        if guard.1.is_some_and(|at| at.elapsed() < Duration::from_secs(15)) {
            return guard.0;
        }
    }
    remember_process_observation(&snapshot_process_names_lower())
}

fn snapshot_process_names_lower() -> Vec<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    let mut names = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return names;
        }
        let mut pe = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..std::mem::zeroed()
        };
        if Process32FirstW(snap, &raw mut pe) != 0 {
            loop {
                let len = pe
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(pe.szExeFile.len());
                if len > 0 {
                    let name = String::from_utf16_lossy(&pe.szExeFile[..len])
                        .trim()
                        .to_ascii_lowercase();
                    if !name.is_empty() {
                        names.push(name);
                    }
                }
                if Process32NextW(snap, &raw mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    names
}

#[derive(Debug, Default, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OemStatus {
    pub observed: bool,
    pub osd_running: bool,
    pub controller_running: bool,
    pub update_running: bool,
    pub osd_enabled: bool,
    pub controller_enabled: bool,
    pub update_enabled: bool,
}

impl OemStatus {
    fn from_names(names: &[String], enabled: impl Fn(&str) -> bool) -> Self {
        let running = |targets: &[&str]| names.iter().any(|n| targets.contains(&n.as_str()));
        Self {
            observed: !names.is_empty(),
            osd_running: running(KNOWN_OEM_OSD_PROCESSES),
            controller_running: running(&[
                "pcmanagermainservice.exe", "mbamainservice.exe",
                "mbaprocesswatcher.exe", "huntercampservice.exe",
            ]),
            update_running: running(KNOWN_OEM_UPDATE_PROCESSES),
            osd_enabled: enabled("OSDServer") || enabled("OSDService") || enabled("Huawei OSDMainService"),
            controller_enabled: enabled("MBAMainService") || enabled("HunterCampService"),
            update_enabled: enabled("HnUpdateService"),
        }
    }

    pub fn conflicts(self) -> bool {
        self.osd_running || self.controller_running || self.osd_enabled || self.controller_enabled
    }

    pub fn update_active(self) -> bool {
        self.update_running || self.update_enabled
    }

    pub fn needs_startup_takeover(self, mode: &str, attempted: bool) -> bool {
        mode == "full" && self.observed
            && (self.osd_running || self.controller_running || (!attempted && self.update_running))
    }

    pub fn summary(self) -> &'static str {
        if !self.observed {
            "暂时无法确认官方进程状态"
        } else if self.osd_running {
            "官方 OSD 仍在运行，可能与 MagicDeck 重复显示"
        } else if self.osd_enabled {
            "官方 OSD 当前未运行，但服务仍可启动"
        } else if self.controller_running || self.controller_enabled {
            "未检测到官方 OSD，电脑管家控制服务仍可运行"
        } else if self.update_active() {
            "未检测到官方 OSD 和控制服务，自动更新服务仍可运行"
        } else {
            "未检测到运行中的官方 OSD、控制服务或自动更新进程"
        }
    }
}

fn service_enabled(name: &str) -> bool {
    let key = format!(r"SYSTEM\CurrentControlSet\Services\{name}");
    registry::read_hklm_dword(&key, "Start").is_some_and(|value| value != 4)
}

pub fn oem_status() -> OemStatus {
    OemStatus::from_names(&snapshot_process_names_lower(), service_enabled)
}

pub fn should_yield_hotkeys_for(mode: &str, pc_manager_running: bool) -> bool {
    match mode {
        "yield" => true,
        "auto" => pc_manager_running,
        _ => false,
    }
}

/// Returns true if H-Super should yield duplicate Fn/OSD handling to an active OEM PC Manager.
pub fn should_yield_hotkeys() -> bool {
    let mode = read_mode();
    if mode == "full" {
        return false;
    }
    should_yield_hotkeys_for(&mode, is_pc_manager_running())
}

pub fn read_state() -> PcManagerCompatState {
    let mode = read_mode();
    let names = snapshot_process_names_lower();
    let pc_manager_running = remember_process_observation(&names);
    let currently_yielding = should_yield_hotkeys_for(&mode, pc_manager_running);
    PcManagerCompatState {
        mode,
        pc_manager_running,
        currently_yielding,
        oem: OemStatus::from_names(&names, service_enabled),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_rechecks_late_osd_but_respects_compatibility_and_update_locks() {
        let idle = OemStatus::from_names(&["explorer.exe".into()], |_| false);
        assert!(!idle.needs_startup_takeover("full", false));
        let late = OemStatus::from_names(&["osd_daemon.exe".into()], |_| false);
        assert!(late.needs_startup_takeover("full", true));
        assert!(!late.needs_startup_takeover("auto", false));
        assert!(!late.needs_startup_takeover("yield", false));
        let locked = OemStatus::from_names(&["explorer.exe".into()], |n| n == "HnUpdateService");
        assert!(!locked.conflicts());
        assert!(locked.update_active());
        assert!(!locked.needs_startup_takeover("full", true));
        let running = OemStatus::from_names(&["hnupdateservice.exe".into()], |_| false);
        assert!(running.needs_startup_takeover("full", false));
        assert!(!running.needs_startup_takeover("full", true));
        let pending = OemStatus::from_names(&["explorer.exe".into()], |n| n == "OSDServer");
        assert!(pending.conflicts());
        assert!(!OemStatus::from_names(&[], |_| false).observed);
    }

    #[test]
    fn resolves_compatibility_modes_and_oem_process_names() {
        assert_eq!(normalize_mode("full").unwrap(), "full");
        assert_eq!(normalize_mode("AUTO").unwrap(), "auto");
        assert_eq!(normalize_mode("yield").unwrap(), "yield");
        assert!(normalize_mode("bad").is_err());

        assert!(!should_yield_hotkeys_for("full", true));
        assert!(should_yield_hotkeys_for("auto", true));
        assert!(!should_yield_hotkeys_for("auto", false));
        assert!(should_yield_hotkeys_for("yield", false));

        assert!(is_known_oem_process_name("MBAMainService.exe"));
        assert!(is_known_oem_process_name("PCManagerMainService.exe"));
        assert!(is_known_oem_process_name("MBAProcessWatcher.exe"));
        assert!(is_known_oem_process_name("OSDServer.exe"));
        assert!(is_known_oem_process_name("osdservice.exe"));
        assert!(is_known_oem_process_name("StartOsdServer.exe"));
        assert!(is_known_oem_process_name("OSD_Daemon.exe"));
        assert!(is_known_oem_process_name("HunterCampService.exe"));
        assert!(!is_known_oem_process_name("MagicDeck.exe"));
    }
}
