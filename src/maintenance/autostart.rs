use crate::maintenance::logger;
use crate::native::registry;
use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::Mutex;
use windows::core::{BSTR, VARIANT};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::TaskScheduler::{
    ITaskService, TaskScheduler, TASK_CREATE_OR_UPDATE, TASK_LOGON_INTERACTIVE_TOKEN,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, LocalFree, ERROR_INSUFFICIENT_BUFFER, HANDLE},
    Security::{
        Authorization::ConvertSidToStringSidW, GetTokenInformation, TokenUser, TOKEN_QUERY,
        TOKEN_USER,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TASK_NAME: &str = "MagicDeck";
const LEGACY_AGENT_TASK: &str = r"\MagicDeck\MagicDeckAgent";
const LEGACY_TASK_FOLDER_PATH: &str = r"\MagicDeck";
const LEGACY_TASK_FOLDER_NAME: &str = "MagicDeck";
const LEGACY_AGENT_TASK_NAME: &str = "MagicDeckAgent";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const AUTOSTART_OPT_OUT_KEY: &str = "App.AutostartOptOut";
static CACHED_ENABLED: Mutex<Option<bool>> = Mutex::new(None);

struct ComGuard(bool);

impl ComGuard {
    fn init_mta() -> Option<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Some(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            Some(Self(false))
        } else {
            None
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Returns true when a CLI launch argument requests background tray-only startup.
pub fn is_tray_launch_arg(arg: &str) -> bool {
    arg == "--tray" || arg == "--agent"
}

fn query_schtask_exists(task_name: &str) -> bool {
    std::process::Command::new(crate::native::win32::system32_exe("schtasks.exe"))
        .args(["/Query", "/TN", task_name])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .is_ok_and(|res| res.status.success())
}

pub(crate) fn with_task_service<T>(work: impl FnOnce(&ITaskService) -> Result<T, String>) -> Result<T, String> {
    let _com = ComGuard::init_mta().ok_or_else(|| "CoInitializeEx failed".to_string())?;
    let service: ITaskService =
        unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| format!("CoCreateInstance(TaskScheduler) failed: {e}"))?;
    let empty = VARIANT::default();
    unsafe { service.Connect(&empty, &empty, &empty, &empty) }
        .map_err(|e| format!("ITaskService::Connect failed: {e}"))?;
    work(&service)
}

fn current_user_sid() -> Option<String> {
    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }
    struct LocalMem(*mut c_void);
    impl Drop for LocalMem {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    let mut raw_token: HANDLE = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } == 0
        || raw_token.is_null()
    {
        return None;
    }
    let token = OwnedHandle(raw_token);
    let mut size = 0u32;
    unsafe {
        if GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut size) == 0
            && windows_sys::Win32::Foundation::GetLastError() != ERROR_INSUFFICIENT_BUFFER
        {
            return None;
        }
        if (size as usize) < size_of::<TOKEN_USER>() {
            return None;
        }
        let mut buf = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        if GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), size, &mut size) == 0 {
            return None;
        }
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        let mut text = null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 || text.is_null() {
            return None;
        }
        let _mem = LocalMem(text.cast());
        let mut len = 0usize;
        while *text.add(len) != 0 {
            len += 1;
        }
        String::from_utf16(std::slice::from_raw_parts(text, len)).ok()
    }
}

fn cleanup_legacy_agent_task() {
    let _ = std::process::Command::new(crate::native::win32::system32_exe("schtasks.exe"))
        .args(["/Delete", "/TN", LEGACY_AGENT_TASK, "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    // Windows Task Scheduler cannot create root task "\MagicDeck" while folder "\MagicDeck" exists.
    let _ = with_task_service(|service| {
        let Ok(folder) = (unsafe { service.GetFolder(&BSTR::from(LEGACY_TASK_FOLDER_PATH)) }) else {
            return Ok(());
        };
        unsafe {
            let _ = folder.DeleteTask(&BSTR::from(LEGACY_AGENT_TASK_NAME), 0);
            let empty_tasks = folder
                .GetTasks(1)
                .and_then(|c| c.Count())
                .map(|n| n == 0)
                .unwrap_or(false);
            let empty_subfolders = folder
                .GetFolders(0)
                .and_then(|c| c.Count())
                .map(|n| n == 0)
                .unwrap_or(false);
            if empty_tasks && empty_subfolders {
                drop(folder);
                if let Ok(root) = service.GetFolder(&BSTR::from(r"\")) {
                    let _ = root.DeleteFolder(&BSTR::from(LEGACY_TASK_FOLDER_NAME), 0);
                }
            }
        }
        Ok(())
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskStatus {
    Enabled,
    Disabled,
    Missing,
}

fn is_task_not_found_hr(code: i32) -> bool {
    const HR_FILE_NOT_FOUND: i32 = 0x8007_0002_u32 as i32;
    const HR_PATH_NOT_FOUND: i32 = 0x8007_0003_u32 as i32;
    code == HR_FILE_NOT_FOUND || code == HR_PATH_NOT_FOUND
}

fn query_task_status_via_com(folder_path: &str, task_name: &str) -> Result<TaskStatus, String> {
    with_task_service(|service| {
        let folder = match unsafe { service.GetFolder(&BSTR::from(folder_path)) } {
            Ok(f) => f,
            Err(e) if is_task_not_found_hr(e.code().0) => return Ok(TaskStatus::Missing),
            Err(e) => return Err(format!("GetFolder({folder_path}) failed: {e}")),
        };
        let task = match unsafe { folder.GetTask(&BSTR::from(task_name)) } {
            Ok(t) => t,
            Err(e) if is_task_not_found_hr(e.code().0) => return Ok(TaskStatus::Missing),
            Err(e) => return Err(format!("GetTask({task_name}) failed: {e}")),
        };
        let enabled = unsafe { task.Enabled() }
            .map(|v| v.0 != 0)
            .unwrap_or(true);
        Ok(if enabled {
            TaskStatus::Enabled
        } else {
            TaskStatus::Disabled
        })
    })
}

pub fn invalidate_cache() {
    *CACHED_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn is_enabled() -> bool {
    if let Some(v) = *CACHED_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) {
        return v;
    }
    let main_enabled = match query_task_status_via_com(r"\", TASK_NAME) {
        Ok(TaskStatus::Enabled) => true,
        Ok(TaskStatus::Disabled | TaskStatus::Missing) => false,
        Err(_) => query_schtask_exists(TASK_NAME),
    };
    let legacy_enabled = if main_enabled {
        false
    } else {
        match query_task_status_via_com(LEGACY_TASK_FOLDER_PATH, LEGACY_AGENT_TASK_NAME) {
            Ok(TaskStatus::Enabled) => true,
            Ok(TaskStatus::Disabled | TaskStatus::Missing) => false,
            Err(_) => query_schtask_exists(LEGACY_AGENT_TASK),
        }
    };
    let enabled = main_enabled
        || legacy_enabled
        || registry::read_hkcu_string(RUN_KEY, TASK_NAME).is_some();
    *CACHED_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = Some(enabled);
    enabled
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub(crate) fn build_task_xml(exe_str: &str, user_sid: Option<&str>) -> String {
    let xml_escaped = escape_xml(exe_str);
    let working_dir_xml = Path::new(exe_str)
        .parent()
        .and_then(|p| p.to_str())
        .filter(|s| !s.is_empty())
        .map(|d| format!("\n      <WorkingDirectory>{}</WorkingDirectory>", escape_xml(d)))
        .unwrap_or_default();
    // Task Scheduler schema rejects `<GroupId>` combined with `<LogonType>InteractiveToken</LogonType>`;
    // bind `<UserId>{SID}` when available, and omit LogonType in the `<GroupId>` fallback.
    let (trigger_uid_xml, principal_xml) = match user_sid.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sid) => {
            let sid_escaped = escape_xml(sid);
            (
                format!("\n      <UserId>{sid_escaped}</UserId>"),
                format!(
                    "<UserId>{sid_escaped}</UserId>\n      <LogonType>InteractiveToken</LogonType>\n      <RunLevel>HighestAvailable</RunLevel>"
                ),
            )
        }
        None => (
            String::new(),
            "<GroupId>S-1-5-32-545</GroupId>\n      <RunLevel>HighestAvailable</RunLevel>"
                .to_string(),
        ),
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>{trigger_uid_xml}
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      {principal_xml}
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>Parallel</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
    <RestartOnFailure>
      <Count>3</Count>
      <Interval>PT1M</Interval>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{xml_escaped}</Command>
      <Arguments>--tray</Arguments>{working_dir_xml}
    </Exec>
  </Actions>
</Task>
"#
    )
}

fn register_task_via_com(xml: &str) -> Result<(), String> {
    with_task_service(|service| {
        let root = unsafe { service.GetFolder(&BSTR::from(r"\")) }
            .map_err(|e| format!("GetFolder(\\) failed: {e}"))?;
        let empty = VARIANT::default();
        unsafe {
            root.RegisterTask(
                &BSTR::from(TASK_NAME),
                &BSTR::from(xml),
                TASK_CREATE_OR_UPDATE.0,
                &empty,
                &empty,
                TASK_LOGON_INTERACTIVE_TOKEN,
                &empty,
            )
        }
        .map(|_| ())
        .map_err(|e| format!("RegisterTask failed: {e}"))
    })
}

fn extract_xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let rest = &xml[start..];
    let end = rest.find(&close)?;
    Some(rest[..end].trim())
}

fn task_xml_needs_repair(xml: &str, expected_exe: Option<&str>) -> bool {
    if xml.contains("<DisallowStartIfOnBatteries>true</DisallowStartIfOnBatteries>")
        || xml.contains("<StopIfGoingOnBatteries>true</StopIfGoingOnBatteries>")
        || !xml.contains("<Arguments>--tray</Arguments>")
        || !xml.contains("<RestartOnFailure>")
    {
        return true;
    }
    if let Some(exe) = expected_exe.map(str::trim).filter(|s| !s.is_empty()) {
        let expected_escaped = escape_xml(exe);
        let cmd_matches = extract_xml_tag(xml, "Command")
            .is_some_and(|cmd| cmd.eq_ignore_ascii_case(&expected_escaped));
        if !cmd_matches {
            return true;
        }
    }
    false
}

fn main_task_needs_repair() -> bool {
    let Ok((enabled, xml)) = with_task_service(|service| {
        let root = unsafe { service.GetFolder(&BSTR::from(r"\")) }
            .map_err(|e| format!("GetFolder failed: {e}"))?;
        let task = unsafe { root.GetTask(&BSTR::from(TASK_NAME)) }
            .map_err(|e| format!("GetTask failed: {e}"))?;
        let enabled = unsafe { task.Enabled() }.map(|v| v.0 != 0).unwrap_or(false);
        let xml = unsafe { task.Xml() }
            .map(|b| b.to_string())
            .map_err(|e| format!("Xml failed: {e}"))?;
        Ok((enabled, xml))
    }) else {
        return false;
    };
    if !enabled {
        return false;
    }
    let installed = crate::maintenance::installer::installed_exe();
    let expected = installed
        .exists()
        .then(|| installed.to_string_lossy().into_owned());
    task_xml_needs_repair(&xml, expected.as_deref())
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    let _ = registry::write_hkcu_flag(
        registry::H_SUPER_KEY,
        AUTOSTART_OPT_OUT_KEY,
        if enabled { None } else { Some(true) },
    );
    cleanup_legacy_agent_task();
    if !enabled {
        let _ = std::process::Command::new(crate::native::win32::system32_exe("schtasks.exe"))
            .args(["/Delete", "/TN", TASK_NAME, "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let _ = registry::write_hkcu_string(RUN_KEY, TASK_NAME, None);
        *CACHED_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = Some(false);
        return Ok(());
    }
    let installed = crate::maintenance::installer::installed_exe();
    let exe = if installed.exists() {
        installed
    } else {
        std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?
    };
    let exe_str = exe.to_string_lossy();
    let user_sid = current_user_sid();
    let xml = build_task_xml(&exe_str, user_sid.as_deref());

    let com_ok = if user_sid.is_some() {
        match register_task_via_com(&xml) {
            Ok(()) => true,
            Err(e) => {
                logger::warn(&format!("COM RegisterTask fallback to schtasks XML: {e}"));
                false
            }
        }
    } else {
        false
    };

    let created_via_xml = if com_ok {
        true
    } else {
        let mut utf16_bytes = vec![0xFFu8, 0xFEu8];
        for u in xml.encode_utf16() {
            utf16_bytes.extend_from_slice(&u.to_le_bytes());
        }
        if let Some(tmp_xml) = write_temp_task_xml(&utf16_bytes) {
            let out = std::process::Command::new(crate::native::win32::system32_exe("schtasks.exe"))
                .args([
                    "/Create",
                    "/TN",
                    TASK_NAME,
                    "/XML",
                    &tmp_xml.to_string_lossy(),
                    "/F",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            let _ = std::fs::remove_file(&tmp_xml);
            out.is_ok_and(|o| o.status.success())
        } else {
            false
        }
    };

    if created_via_xml {
        let _ = registry::write_hkcu_string(RUN_KEY, TASK_NAME, None);
        *CACHED_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = Some(true);
        return Ok(());
    }

    let res = std::process::Command::new(crate::native::win32::system32_exe("schtasks.exe"))
        .args([
            "/Create",
            "/TN",
            TASK_NAME,
            "/TR",
            &format!("\"{exe_str}\" --tray"),
            "/SC",
            "ONLOGON",
            "/RL",
            "HIGHEST",
            "/F",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    if let Ok(out) = res {
        if out.status.success() {
            let _ = registry::write_hkcu_string(RUN_KEY, TASK_NAME, None);
            *CACHED_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = Some(true);
            return Ok(());
        }
    }
    // Fallback to HKCU Run when non-admin or schtasks unavailable
    let r = registry::write_hkcu_string(RUN_KEY, TASK_NAME, Some(&format!("\"{exe_str}\" --tray")));
    if r.is_ok() {
        *CACHED_ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = Some(true);
    }
    r
}

fn write_temp_task_xml(utf16_bytes: &[u8]) -> Option<std::path::PathBuf> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "MagicDeckTask-{}-{nanos}-{seq}.xml",
        std::process::id()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .ok()?;
    if file.write_all(utf16_bytes).is_err() {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some(path)
}

/// Runs the elevated logon task immediately (no UAC prompt). Returns true if started.
pub fn try_run_task() -> bool {
    std::process::Command::new(crate::native::win32::system32_exe("schtasks.exe"))
        .args(["/Run", "/TN", TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Replaces legacy `\MagicDeck\MagicDeckAgent`, HKCU Run fallback, or fallback `/TR` battery limits.
pub fn migrate_legacy_if_needed() {
    let has_legacy_agent = query_schtask_exists(LEGACY_AGENT_TASK);
    let has_run_key = registry::read_hkcu_string(RUN_KEY, TASK_NAME).is_some();
    let needs_battery_repair = main_task_needs_repair();
    if !has_legacy_agent && !has_run_key && !needs_battery_repair {
        return;
    }
    let opt_out = registry::read_hkcu_flag(registry::H_SUPER_KEY, AUTOSTART_OPT_OUT_KEY)
        .unwrap_or(false);
    logger::info(&format!(
        "Migrating autostart task (legacy_agent={has_legacy_agent}, hkcu_run={has_run_key}, battery_repair={needs_battery_repair}, opt_out={opt_out})"
    ));
    let _ = set_enabled(!opt_out);
}

/// Reconciles autostart during NSIS install/upgrade without overriding explicit opt-out.
pub fn reconcile_on_install(is_fresh: bool) -> Result<(), String> {
    let has_legacy_agent = query_schtask_exists(LEGACY_AGENT_TASK);
    let has_run_key = registry::read_hkcu_string(RUN_KEY, TASK_NAME).is_some();
    let has_main_task = query_schtask_exists(TASK_NAME);
    let opt_out = registry::read_hkcu_flag(registry::H_SUPER_KEY, AUTOSTART_OPT_OUT_KEY)
        .unwrap_or(false);
    if !opt_out && (has_legacy_agent || has_run_key || has_main_task || is_fresh) {
        set_enabled(true)
    } else {
        set_enabled(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_xml_escapes_path_and_sets_tray_and_battery_flags() {
        let xml = build_task_xml(
            r#"C:\Program Files\Magic & "Deck"\MagicDeck.exe"#,
            Some("S-1-5-21-100-200-300-1001"),
        );
        assert!(xml.contains(r"<Command>C:\Program Files\Magic &amp; &quot;Deck&quot;\MagicDeck.exe</Command>"));
        assert!(xml.contains("<Arguments>--tray</Arguments>"));
        assert!(xml.contains("<UserId>S-1-5-21-100-200-300-1001</UserId>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<MultipleInstancesPolicy>Parallel</MultipleInstancesPolicy>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<RestartOnFailure>"));
        assert!(xml.contains("<Count>3</Count>"));
        assert!(xml.contains("<Interval>PT1M</Interval>"));
    }

    #[test]
    fn task_xml_repair_detects_missing_restart_and_stale_command_case_insensitively() {
        let exe = r#"C:\Program Files\MagicDeck\MagicDeck.exe"#;
        let fresh = build_task_xml(exe, Some("S-1-5-21-100-200-300-1001"));
        assert!(!task_xml_needs_repair(&fresh, Some(exe)));
        assert!(!task_xml_needs_repair(
            &fresh,
            Some(r#"c:\program files\magicdeck\magicdeck.exe"#)
        ));
        assert!(task_xml_needs_repair(
            &fresh,
            Some(r#"D:\Tools\MagicDeck\MagicDeck.exe"#)
        ));
        let without_restart = fresh.replace(
            "<RestartOnFailure>\n      <Count>3</Count>\n      <Interval>PT1M</Interval>\n    </RestartOnFailure>",
            "",
        );
        assert!(task_xml_needs_repair(&without_restart, Some(exe)));
    }

    #[test]
    fn group_fallback_task_xml_omits_incompatible_interactive_token_logon_type() {
        let xml = build_task_xml(r#"C:\Program Files\MagicDeck\MagicDeck.exe"#, None);
        assert!(xml.contains("<GroupId>S-1-5-32-545</GroupId>"));
        assert!(!xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
    }

    #[test]
    fn tray_launch_args_include_legacy_agent_flag() {
        assert!(is_tray_launch_arg("--tray"));
        assert!(is_tray_launch_arg("--agent"));
        assert!(!is_tray_launch_arg("--window"));
        assert!(!is_tray_launch_arg(""));
    }
}
