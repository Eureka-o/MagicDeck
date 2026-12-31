use crate::features::charge_limit;
use crate::maintenance::autostart;
use crate::native::registry;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, REG_BINARY, REG_DWORD, REG_EXPAND_SZ, REG_SZ,
    REG_VALUE_TYPE,
};
use windows_sys::Win32::System::Services::{
    SERVICE_AUTO_START, SERVICE_DEMAND_START, SERVICE_DISABLED,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\MagicDeck";
const MACHINE_REG_KEY: &str = r"SOFTWARE\MagicDeck";
const OEM_TAKEOVER_KEY: &str = "Setup.OemTakeoverV2";
const OEM_TAKEOVER_VERSION: u32 = 2;
const LEGACY_DISABLED_SERVICES_KEY: &str = "Setup.DisabledOemServices";
// Separate from settings, import/export and the old NSIS uninstall key. A new key
// directly under HKLM\SOFTWARE inherits the machine's administrator write ACL.
const RECOVERY_KEY: &str = r"SOFTWARE\MagicDeck.OemRecovery";
const RUN_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
const WOW_RUN_SUBKEY: &str = r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Run";
const MAX_SNAPSHOT_BYTES: usize = 1_048_576;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SavedOemTask {
    path: String,
    executable: String,
    arguments: String,
    working_dir: String,
    user: String,
    group: String,
    logon: i32,
    run_level: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SavedRunValue {
    root: String, // "HKLM" | "HKCU"
    subkey: String,
    name: String,
    reg_type: u32, // REG_SZ (1) | REG_EXPAND_SZ (2)
    value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SavedOemService {
    name: String,
    image_path: String,
    orig_start_type: u32,
    had_failure_actions: bool,
    // Explicit null is a confirmed absence. Missing fields are incomplete.
    #[serde(deserialize_with = "Option::deserialize")]
    failure_actions_hex: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    failure_actions_flag: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct OemTakeoverRecord {
    version: u32,
    user_sid: Option<String>,
    tasks: Vec<SavedOemTask>,
    run_values: Vec<SavedRunValue>,
    services: Vec<SavedOemService>,
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
fn hex_to_bytes(hex: &str) -> Result<Vec<u8>, String> {
    let s = hex.trim();
    if s.len() % 2 != 0 {
        return Err(format!("invalid hex length: {}", s.len()));
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let raw = s.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        let hi = hex_nibble(raw[i]).ok_or_else(|| format!("invalid hex byte at index {i}"))?;
        let lo =
            hex_nibble(raw[i + 1]).ok_or_else(|| format!("invalid hex byte at index {}", i + 1))?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Ok(out)
}

fn merge_takeover_record(
    existing: &mut OemTakeoverRecord,
    new_tasks: Vec<SavedOemTask>,
    new_runs: Vec<SavedRunValue>,
    new_services: Vec<SavedOemService>,
) {
    existing.version = OEM_TAKEOVER_VERSION;
    for t in new_tasks {
        if !existing
            .tasks
            .iter()
            .any(|x| x.path.eq_ignore_ascii_case(&t.path))
        {
            existing.tasks.push(t);
        }
    }
    for rv in new_runs {
        if !existing.run_values.iter().any(|x| {
            x.root.eq_ignore_ascii_case(&rv.root)
                && x.subkey.eq_ignore_ascii_case(&rv.subkey)
                && x.name.eq_ignore_ascii_case(&rv.name)
        }) {
            existing.run_values.push(rv);
        }
    }
    for svc in new_services {
        if !existing
            .services
            .iter()
            .any(|x| x.name.eq_ignore_ascii_case(&svc.name))
        {
            existing.services.push(svc);
        }
    }
}

fn current_sid() -> Result<String, String> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        Security::{GetLengthSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err("无法确认 OEM 恢复记录所属的用户".into());
    }
    let mut buf = [0usize; 64];
    let mut len = 0;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut len,
        )
    };
    unsafe { CloseHandle(token) };
    if ok == 0 || (len as usize) < std::mem::size_of::<TOKEN_USER>() {
        return Err("无法读取 OEM 恢复记录所属的用户 SID".into());
    }
    // TokenUser returns the SID in the same aligned buffer.
    let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let bytes = unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), GetLengthSid(sid) as usize) };
    Ok(bytes_to_hex(bytes))
}

fn validate_record(rec: &OemTakeoverRecord, paths: &OemPaths, sid: &str) -> Result<(), String> {
    if rec.version != OEM_TAKEOVER_VERSION {
        return Err(format!("不支持的 OEM 恢复记录版本 {}", rec.version));
    }
    let has_user_values = rec.run_values.iter().any(|v| v.root == "HKCU");
    if rec.user_sid.as_deref() != has_user_values.then_some(sid) {
        return Err("OEM 启动项属于其他用户或缺少用户标识，请使用原接管账户恢复".into());
    }
    let mut names = HashSet::new();
    for service in &rec.services {
        if !service.valid(paths) || !names.insert(service.name.to_ascii_lowercase()) {
            return Err(format!("无效或重复的 OEM 服务快照：{}", service.name));
        }
    }
    for task in &rec.tasks {
        if !task.valid(paths) || !names.insert(task.path.to_ascii_lowercase()) {
            return Err(format!("无效或重复的 OEM 任务快照：{}", task.path));
        }
    }
    for run in &rec.run_values {
        let key = format!("{}\\{}\\{}", run.root, run.subkey, run.name).to_ascii_lowercase();
        if !run.valid(paths) || !names.insert(key.clone()) {
            return Err(format!("无效或重复的 OEM 启动项快照：{key}"));
        }
    }
    Ok(())
}

fn decode_record(raw: &str, paths: &OemPaths, sid: &str) -> Result<OemTakeoverRecord, String> {
    let rec = serde_json::from_str(raw).map_err(|e| format!("无法解析 OEM 恢复记录：{e}"))?;
    validate_record(&rec, paths, sid)?;
    Ok(rec)
}

fn load_takeover_record() -> Result<Option<OemTakeoverRecord>, String> {
    let raw = read_snapshot_string(HKEY_LOCAL_MACHINE, RECOVERY_KEY, OEM_TAKEOVER_KEY)?;
    raw.map(|s| decode_record(&s, OemPaths::system(), &current_sid()?))
        .transpose()
}

// Neither the old service list nor HKCU V2 proves that an administrator
// captured the data. Never promote, apply or delete either as a fallback.
fn check_legacy_records(
    mut read: impl FnMut(&str) -> Result<Option<String>, String>,
) -> Result<(), String> {
    for key in [OEM_TAKEOVER_KEY, LEGACY_DISABLED_SERVICES_KEY] {
        if read(key)?.is_some() {
            return Err(format!(
                "发现旧版 HKCU\\Software\\MagicDeck\\{key}，无法验证来源，已保留原记录。请由管理员核对并恢复原厂设置后再处理旧记录。"
            ));
        }
    }
    Ok(())
}

fn ensure_no_legacy_records() -> Result<(), String> {
    check_legacy_records(|name| {
        read_snapshot_string(HKEY_CURRENT_USER, registry::H_SUPER_KEY, name)
    })
}

fn save_takeover_record(rec: &OemTakeoverRecord) -> Result<(), String> {
    validate_record(rec, OemPaths::system(), &current_sid()?)?;
    let json = serde_json::to_string(rec)
        .map_err(|e| format!("Failed to serialize {OEM_TAKEOVER_KEY}: {e}"))?;
    if (json.encode_utf16().count() + 1) * 2 > MAX_SNAPSHOT_BYTES {
        return Err("OEM 恢复记录过大，已取消接管".into());
    }
    registry::set_string(
        HKEY_LOCAL_MACHINE,
        RECOVERY_KEY,
        OEM_TAKEOVER_KEY,
        Some(&json),
    )?;
    if load_takeover_record()?.as_ref() != Some(rec) {
        return Err("无法核实已写入的 OEM 恢复记录，已取消接管".into());
    }
    Ok(())
}

pub fn install_dir() -> PathBuf {
    if let Some(loc) = registry::read_hklm_string(MACHINE_REG_KEY, "InstallLocation") {
        let trimmed = loc.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
    PathBuf::from(pf).join("MagicDeck")
}

pub fn installed_exe() -> PathBuf {
    install_dir().join("MagicDeck.exe")
}

pub fn is_installed() -> bool {
    installed_exe().exists()
}

pub fn is_installed_copy() -> bool {
    let Ok(cur) = std::env::current_exe() else {
        return false;
    };
    cur.to_string_lossy()
        .eq_ignore_ascii_case(&installed_exe().to_string_lossy())
}

fn install_log(msg: &str) {
    use std::io::Write;
    let logs = install_dir().join("Logs");
    let _ = std::fs::create_dir_all(&logs);
    let path = logs.join("MagicDeck.log");
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "[{ts}] [INSTALL] {msg}");
    }
}

fn wider_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn process_image_path_lower(pid: u32) -> String {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        if ok != 0 && len > 0 {
            String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase()
        } else {
            String::new()
        }
    }
}

fn terminate_pids_and_wait(pids: &[u32], timeout_ms: u32) -> usize {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_TERMINATE,
    };
    const SYNCHRONIZE: u32 = 0x0010_0000;
    let mut killed = 0usize;
    for &pid in pids {
        if pid <= 4 || pid == std::process::id() {
            continue;
        }
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, 0, pid);
            let h = if h.is_null() {
                OpenProcess(PROCESS_TERMINATE, 0, pid)
            } else {
                h
            };
            if h.is_null() {
                continue;
            }
            if TerminateProcess(h, 1) != 0 {
                killed += 1;
                if timeout_ms > 0 {
                    let _ = WaitForSingleObject(h, timeout_ms) == WAIT_OBJECT_0;
                }
            }
            CloseHandle(h);
        }
    }
    killed
}

fn snapshot_processes() -> Vec<(u32, String)> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return out;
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
                    let name = String::from_utf16_lossy(&pe.szExeFile[..len]).to_ascii_lowercase();
                    out.push((pe.th32ProcessID, name));
                }
                if Process32NextW(snap, &raw mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

fn signal_quit_events() {
    crate::native::win32::signal_show_event("Local\\MagicDeckUiQuit");
    crate::native::win32::signal_show_event("Local\\MagicDeckTrayQuit");
    crate::native::win32::signal_show_event("Local\\MagicDeckQuit");
}

fn other_installed_pids() -> Vec<u32> {
    let mut dir_lower = install_dir().to_string_lossy().to_ascii_lowercase();
    if !dir_lower.ends_with('\\') {
        dir_lower.push('\\');
    }
    let my_pid = std::process::id();
    snapshot_processes()
        .into_iter()
        .filter(|(pid, name)| *pid != my_pid && name == "magicdeck.exe")
        .filter(|(pid, _)| process_image_path_lower(*pid).starts_with(&dir_lower))
        .map(|(pid, _)| pid)
        .collect()
}

fn kill_other_installed_instances() {
    let pids = other_installed_pids();
    if !pids.is_empty() {
        let _ = terminate_pids_and_wait(&pids, 1000);
    }
}

fn stop_running_instances(max_wait_ms: u64) {
    signal_quit_events();
    let step_ms = 100u64;
    let max_steps = (max_wait_ms + step_ms - 1) / step_ms;
    for _ in 0..max_steps {
        if other_installed_pids().is_empty() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(step_ms));
    }
    let remaining = other_installed_pids();
    if !remaining.is_empty() {
        install_log(&format!(
            "Graceful quit timed out after {max_wait_ms}ms, terminating installed MagicDeck.exe PIDs: {remaining:?}"
        ));
        let _ = terminate_pids_and_wait(&remaining, 1000);
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

pub fn install_local(
    start_with_windows: bool,
    recommended: bool,
    disable_oem: bool,
) -> Result<(), String> {
    let src = std::env::current_exe().map_err(|e| format!("Current exe unknown: {e}"))?;
    let dir = install_dir();
    let dst = installed_exe();
    install_log(&format!(
        "install_local start: src={} dst={} start_with_windows={} recommended={} disable_oem={}",
        src.display(),
        dst.display(),
        start_with_windows,
        recommended,
        disable_oem
    ));

    // Stop any running installed copy gracefully first (so tray icon & mutex release cleanly)
    if !is_installed_copy() {
        stop_running_instances(4000);
    }

    std::fs::create_dir_all(&dir).map_err(|e| format!("Failed to create Program Files dir: {e}"))?;
    if !src.to_string_lossy().eq_ignore_ascii_case(&dst.to_string_lossy()) {
        // On Windows, a just-killed .exe can stay locked for 1-3s by Defender/kernel section mapping,
        // but renaming it aside (MagicDeck.exe -> MagicDeck.exe.old) succeeds immediately and lets
        // us write the fresh MagicDeck.exe with zero sharing violations (os error 32).
        let old = dir.join("MagicDeck.exe.old");
        let _ = std::fs::remove_file(&old);
        let mut renamed_old = false;
        if dst.exists() {
            if let Err(e) = std::fs::rename(&dst, &old) {
                install_log(&format!("Rename old exe skipped ({e}), will overwrite directly"));
            } else {
                renamed_old = true;
                install_log("Renamed previous exe to MagicDeck.exe.old");
            }
        }

        let mut last_err = None;
        for attempt in 0..8 {
            match std::fs::copy(&src, &dst) {
                Ok(_) => {
                    last_err = None;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt == 1 {
                        kill_other_installed_instances();
                        let _ = std::fs::remove_file(&old);
                        if std::fs::rename(&dst, &old).is_ok() {
                            renamed_old = true;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
        }
        if let Some(e) = last_err {
            if renamed_old && !dst.exists() && old.exists() {
                let _ = std::fs::rename(&old, &dst);
            }
            install_log(&format!("Copy failed: {e}"));
            return Err(format!("Failed to copy exe: {e}"));
        }
        let _ = std::fs::remove_file(&old);
        install_log("Copied exe successfully");
    }

    if !recommended {
        registry::write_hkcu_flag(registry::H_SUPER_KEY, "App.FirstRunDefaultsApplied", Some(true))?;
    }

    if start_with_windows {
        let r = autostart::set_enabled(true);
        install_log(&format!("autostart::set_enabled(true) => {:?}", r));
    } else {
        let r = autostart::set_enabled(false);
        install_log(&format!("autostart::set_enabled(false) => {:?}", r));
    }

    let _ = std::fs::remove_file(dir.join("Uninstall.exe"));
    for legacy_dir in ["ui", "profiles", "cleanup"] {
        let _ = std::fs::remove_dir_all(dir.join(legacy_dir));
    }

    register_uninstall_entry(&dst)?;
    create_start_menu_shortcut(&dst);
    create_desktop_shortcut(&dst);
    if disable_oem {
        // Use the same guarded, verified path as a manual takeover. A failed
        // takeover must not prevent the newly installed UI from launching.
        if let Err(e) = take_over_oem_osd() {
            install_log(&format!("OEM takeover error during install: {e}"));
        }
    } else {
        install_log("Keeping OEM PC Manager / OSD services enabled (compatibility mode)");
        if crate::features::pc_manager_compat::read_mode() == "full" {
            let _ = crate::features::pc_manager_compat::set_mode("auto");
        }
    }

    // Start the installed elevated copy in the tray right away, fully detached from the installer.
    // Prefer the Scheduled Task (runs under svchost, elevated, zero job-object inheritance).
    let mut started = false;
    if start_with_windows {
        let ran = autostart::try_run_task();
        install_log(&format!("autostart::try_run_task() => {ran}"));
        if ran {
            for _ in 0..15 {
                std::thread::sleep(std::time::Duration::from_millis(150));
                if is_installed_running() {
                    started = true;
                    break;
                }
            }
        }
    }
    if !started {
        install_log("Task launch did not start app; launching directly via ShellExecuteW");
        let exe_w: Vec<u16> = dst.to_string_lossy().encode_utf16().chain(Some(0)).collect();
        let params_w: Vec<u16> = "--tray".encode_utf16().chain(Some(0)).collect();
        let dir_w: Vec<u16> = dir.to_string_lossy().encode_utf16().chain(Some(0)).collect();
        let verb_w: Vec<u16> = "open".encode_utf16().chain(Some(0)).collect();
        let h = unsafe {
            windows::Win32::UI::Shell::ShellExecuteW(
                None,
                windows::core::PCWSTR(verb_w.as_ptr()),
                windows::core::PCWSTR(exe_w.as_ptr()),
                windows::core::PCWSTR(params_w.as_ptr()),
                windows::core::PCWSTR(dir_w.as_ptr()),
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
            )
        };
        install_log(&format!("ShellExecuteW result = {}", h.0 as isize));
        for _ in 0..15 {
            std::thread::sleep(std::time::Duration::from_millis(150));
            if is_installed_running() {
                started = true;
                break;
            }
        }
    }
    install_log(&format!("install_local finished: app_running={started}"));

    Ok(())
}

pub fn take_over_oem_osd() -> Result<(), String> {
    apply_oem_takeover(false)
}

fn oem_control_guard() -> Result<crate::native::win32::SingleInstanceGuard, String> {
    if !crate::native::win32::is_elevated() {
        return Err("需要管理员权限才能更改官方 OSD 与管家服务。".into());
    }
    // The recovery record is machine-wide, including across logon sessions.
    crate::native::win32::SingleInstanceGuard::acquire(r"Global\MagicDeck.OemControl")
        .ok_or_else(|| "正在更改官方服务，请稍后再试".into())
}

pub(crate) fn apply_oem_takeover(at_startup: bool) -> Result<(), String> {
    let _guard = oem_control_guard()?;
    if at_startup && crate::features::pc_manager_compat::read_mode() != "full" {
        return Err("兼容模式已更改，取消自动接管".into());
    }
    if at_startup {
        take_over_components(true)?;
    } else {
        set_osd_server_enabled(false)?;
    }
    let status = crate::features::pc_manager_compat::oem_status();
    if !status.observed || status.conflicts() || status.update_active() {
        return Err(status.summary().into());
    }
    Ok(())
}

pub fn restore_oem_osd() -> Result<(), String> {
    let _guard = oem_control_guard()?;
    set_osd_server_enabled(true).map_err(|e| {
        install_log(&format!("OEM restore stopped: {e}"));
        e
    })
}

const OEM_SERVICES: &[&str] = &[
    "osdserver",
    "osdservice",
    "mbamainservice",
    "matebookservice",
    "hnbasicservice",
    "hnservicemonitor",
    "hwpccoreservice",
    "hwdeviceservice",
    "honordeviceservice",
    "pcmanagerupdateservice",
    "basicservice",
    "hnrsmservice",
    "hnlcdenhancement",
    "huntercampservice",
    "hnupdateservice",
    "honorpcmanagerservice",
    "huaweipcmanagerservice",
    "pcmanagerservice",
    "huawei osdmainservice",
];

const OEM_EXECUTABLES: &[&str] = &[
    "osd_daemon.exe",
    "osdservice.exe",
    "startosdserver.exe",
    "osdserver.exe",
    "pcmanagermainservice.exe",
    "mbaprocesswatcher.exe",
    "mbamainservice.exe",
    "matebookservice.exe",
    "hnservicemonitor.exe",
    "huntercampservice.exe",
    "hnbasicservice.exe",
    "hnrsmservice.exe",
    "hnlcdenhancement.exe",
    "hnupdateservice.exe",
    "hncheckupdateui.exe",
    "hnupdateclient.exe",
    "pcmanager.exe",
    "hwosd.exe",
    "huaweipcmanager.exe",
    "honorpcmanager.exe",
    "hicenter.exe",
    "hwpccoreservice.exe",
    "osdmainservice.exe",
    "hwdeviceservice.exe",
    "honordeviceservice.exe",
    "pcmanagerupdateservice.exe",
    "basicservice.exe",
    "honorpcmanagerservice.exe",
    "huaweipcmanagerservice.exe",
    "pcmanagerservice.exe",
];

struct OemPaths {
    program_files: String,
    program_files_x86: String,
    system_dir: String,
}

impl OemPaths {
    fn system() -> &'static Self {
        use std::sync::OnceLock;
        use windows::Win32::System::Com::CoTaskMemFree;
        use windows::Win32::UI::Shell::{
            FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, FOLDERID_System, SHGetKnownFolderPath,
            KF_FLAG_DEFAULT,
        };
        fn folder(id: &windows::core::GUID) -> String {
            let Ok(path) = (unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }) else {
                return String::new();
            };
            let s = unsafe { path.to_string() }.unwrap_or_default();
            unsafe { CoTaskMemFree(Some(path.0 as *const _)) };
            s.to_ascii_lowercase()
        }
        static PATHS: OnceLock<OemPaths> = OnceLock::new();
        PATHS.get_or_init(|| OemPaths {
            program_files: folder(&FOLDERID_ProgramFiles),
            program_files_x86: folder(&FOLDERID_ProgramFilesX86),
            system_dir: folder(&FOLDERID_System),
        })
    }

    // Check the executable itself. An OEM token in an argument, a sibling
    // directory or a task display name conveys no authority.
    fn image(&self, path: &str, expand: bool) -> bool {
        let path = path.to_ascii_lowercase();
        let Some((dir, exe)) = path.rsplit_once('\\') else {
            return false;
        };
        if !OEM_EXECUTABLES.contains(&exe) {
            return false;
        }
        if !self.system_dir.is_empty() && dir == format!(r"{}\rpc\osd", self.system_dir) {
            return matches!(
                exe,
                "osdserver.exe"
                    | "osdservice.exe"
                    | "osd_daemon.exe"
                    | "startosdserver.exe"
                    | "osdmainservice.exe"
                    | "hwosd.exe"
            );
        }
        let roots = [
            &*self.program_files,
            &*self.program_files_x86,
            "%programfiles%",
            "%programfiles(x86)%",
        ];
        roots.iter().any(|&root| {
            if root.is_empty() || (!expand && root.starts_with('%')) {
                return false;
            }
            let Some(relative) = dir.strip_prefix(root).and_then(|s| s.strip_prefix('\\')) else {
                return false;
            };
            let mut parts = relative.split('\\');
            matches!(parts.next(), Some("honor" | "huawei"))
                && matches!(
                    parts.next(),
                    Some(
                        "pcmanager"
                            | "honorpcmanager"
                            | "huaweipcmanager"
                            | "osd"
                            | "common"
                            | "basicservice"
                            | "huntercamp"
                            | "hnlcdenhancement"
                            | "hnrsmservice"
                            | "hnupdateservice"
                            | "magicanimation"
                            | "notifcontrolui"
                    )
                )
                && parts.all(|p| {
                    !p.is_empty()
                        && !p.ends_with([' ', '.'])
                        && p.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._- ".contains(&b))
                })
        })
    }

    fn command(&self, raw: &str, expand: bool) -> bool {
        if raw.chars().any(char::is_control) {
            return false;
        }
        let cmd = raw.trim();
        let exe = if let Some(rest) = cmd.strip_prefix('"') {
            let Some((exe, tail)) = rest.split_once('"') else {
                return false;
            };
            if !tail.is_empty() && !tail.starts_with(' ') {
                return false;
            }
            exe
        } else {
            cmd.split(' ').next().unwrap_or_default()
        };
        self.image(exe, expand)
    }
}

fn known_oem_entry(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    OEM_EXECUTABLES
        .iter()
        .any(|exe| exe.strip_suffix(".exe") == Some(stem))
        || matches!(
            stem,
            "hnupdatecheck"
                | "hnupdate"
                | "pcmanagerupdate"
                | "huntercamp"
                | "huawei pc manager"
                | "honor pc manager"
                | "huawei osdmainservice"
        )
}

impl SavedRunValue {
    fn valid(&self, paths: &OemPaths) -> bool {
        matches!(
            (self.root.as_str(), self.subkey.as_str()),
            ("HKLM", RUN_SUBKEY | WOW_RUN_SUBKEY) | ("HKCU", RUN_SUBKEY)
        ) && known_oem_entry(&self.name)
            && matches!(REG_VALUE_TYPE(self.reg_type), REG_SZ | REG_EXPAND_SZ)
            && paths.command(&self.value, self.reg_type == REG_EXPAND_SZ.0)
    }
}

impl SavedOemService {
    fn valid(&self, paths: &OemPaths) -> bool {
        OEM_SERVICES.contains(&self.name.to_ascii_lowercase().as_str())
            && paths.command(&self.image_path, true)
            && matches!(
                self.orig_start_type,
                SERVICE_AUTO_START | SERVICE_DEMAND_START
            )
            && matches!(self.failure_actions_flag, None | Some(0 | 1))
            && match (
                self.had_failure_actions,
                self.failure_actions_hex.as_deref(),
            ) {
                (false, None) => true,
                (true, Some(hex)) => {
                    !hex.is_empty()
                        && hex.len() % 2 == 0
                        && hex.bytes().all(|b| b.is_ascii_hexdigit())
                }
                _ => false,
            }
    }
}

impl SavedOemTask {
    fn valid(&self, paths: &OemPaths) -> bool {
        let Some((folder, name)) = self.path.rsplit_once('\\') else {
            return false;
        };
        matches!(
            folder.to_ascii_lowercase().as_str(),
            "" | r"\honor"
                | r"\huawei"
                | r"\honor\pcmanager"
                | r"\huawei\pcmanager"
                | r"\honor\osd"
                | r"\huawei\osd"
                | r"\osd"
        ) && known_oem_entry(name)
            && paths.image(&self.executable, true)
            && matches!(self.run_level, 0 | 1)
            && (0..=6).contains(&self.logon)
            && !(self.user.is_empty() && self.group.is_empty())
            && [&self.arguments, &self.working_dir, &self.user, &self.group]
                .iter()
                .all(|s| !s.contains('\0'))
    }

    fn verify_live(&self, live: &Self) -> Result<(), String> {
        if self != live {
            return Err("任务的路径、操作或运行账户已更改，已保留当前设置".into());
        }
        Ok(())
    }
}

fn matches_oem_process(paths: &OemPaths, exe_name: &str, full_path: &str) -> bool {
    full_path
        .rsplit_once('\\')
        .is_some_and(|(_, leaf)| leaf.eq_ignore_ascii_case(exe_name))
        && paths.image(full_path, false)
}

fn task_identity(
    task: &windows::Win32::System::TaskScheduler::IRegisteredTask,
) -> Result<SavedOemTask, String> {
    use windows::core::{Interface, BSTR};
    use windows::Win32::System::TaskScheduler::IExecAction;

    fn read(
        task: &windows::Win32::System::TaskScheduler::IRegisteredTask,
    ) -> windows::core::Result<Option<SavedOemTask>> {
        unsafe {
            let path = task.Path()?;
            let def = task.Definition()?;
            let actions = def.Actions()?;
            let mut count = 0;
            actions.Count(&mut count)?;
            if count != 1 {
                return Ok(None);
            }
            let exec = actions.get_Item(1)?.cast::<IExecAction>()?;
            let (mut exe, mut args, mut dir) = (BSTR::new(), BSTR::new(), BSTR::new());
            exec.Path(&mut exe)?;
            exec.Arguments(&mut args)?;
            exec.WorkingDirectory(&mut dir)?;
            let principal = def.Principal()?;
            let (mut user, mut group) = (BSTR::new(), BSTR::new());
            let mut logon = windows::Win32::System::TaskScheduler::TASK_LOGON_TYPE::default();
            let mut level = windows::Win32::System::TaskScheduler::TASK_RUNLEVEL_TYPE::default();
            principal.UserId(&mut user)?;
            principal.GroupId(&mut group)?;
            principal.LogonType(&mut logon)?;
            principal.RunLevel(&mut level)?;
            Ok(Some(SavedOemTask {
                path: path.to_string(),
                executable: exe.to_string(),
                arguments: args.to_string(),
                working_dir: dir.to_string(),
                user: user.to_string(),
                group: group.to_string(),
                logon: logon.0,
                run_level: level.0,
            }))
        }
    }

    read(task)
        .map_err(|e| format!("读取任务标识失败：{e}"))?
        .filter(|t| t.valid(OemPaths::system()))
        .ok_or_else(|| "任务路径或操作不属于受支持的 OEM 任务".into())
}

fn scan_enabled_oem_scheduled_tasks_com() -> Vec<SavedOemTask> {
    use windows::core::{BSTR, VARIANT};
    use windows::Win32::System::TaskScheduler::ITaskFolder;

    fn walk_folder(folder: &ITaskFolder, matched: &mut Vec<SavedOemTask>) {
        if let Ok(tasks) = unsafe { folder.GetTasks(1) } {
            let count = unsafe { tasks.Count() }.unwrap_or(0);
            for idx in 1..=count {
                let Ok(task) = (unsafe { tasks.get_Item(&VARIANT::from(idx)) }) else {
                    continue;
                };
                // Only record tasks confirmed enabled before disabling.
                let enabled = match unsafe { task.Enabled() } {
                    Ok(b) => b,
                    Err(_) => continue,
                };
                if !enabled.as_bool() {
                    continue;
                }
                if unsafe { task.Name() }.is_ok_and(|n| known_oem_entry(&n.to_string())) {
                    if let Ok(snapshot) = task_identity(&task) {
                        matched.push(snapshot);
                    }
                }
            }
        }
        if let Ok(subfolders) = unsafe { folder.GetFolders(0) } {
            let fcount = unsafe { subfolders.Count() }.unwrap_or(0);
            for idx in 1..=fcount {
                if let Ok(sub) = unsafe { subfolders.get_Item(&VARIANT::from(idx)) } {
                    walk_folder(&sub, matched);
                }
            }
        }
    }

    let mut matched = Vec::new();
    let _ = autostart::with_task_service(|service| {
        if let Ok(root) = unsafe { service.GetFolder(&BSTR::from(r"\")) } {
            walk_folder(&root, &mut matched);
        }
        Ok(())
    });
    matched
}

fn set_task_enabled_by_path(
    root: &windows::Win32::System::TaskScheduler::ITaskFolder,
    saved: &SavedOemTask,
    enabled: bool,
) -> Result<(), String> {
    use windows::core::BSTR;
    use windows::Win32::Foundation::VARIANT_BOOL;

    if !saved.valid(OemPaths::system()) {
        return Err("无效的 OEM 任务路径或操作".into());
    }
    let normalized = saved.path.as_str();
    let rel = normalized.trim_start_matches('\\');
    let task = match unsafe { root.GetTask(&BSTR::from(rel)) } {
        Ok(t) => t,
        Err(e) => {
            if let Some((parent, name)) = rel.rsplit_once('\\') {
                let folder = unsafe { root.GetFolder(&BSTR::from(parent)) }
                    .map_err(|fe| format!("GetFolder({parent}) failed: {fe} (GetTask: {e})"))?;
                unsafe { folder.GetTask(&BSTR::from(name)) }
                    .map_err(|te| format!("GetTask({name}) failed: {te}"))?
            } else {
                return Err(format!("GetTask({normalized}) failed: {e}"));
            }
        }
    };
    saved.verify_live(&task_identity(&task)?)?;
    let state = || {
        unsafe { task.Enabled() }
            .map(|v| v.as_bool())
            .map_err(|e| e.to_string())
    };
    if state()? != enabled {
        unsafe { task.SetEnabled(VARIANT_BOOL::from(enabled)) }.map_err(|e| e.to_string())?;
        if state()? != enabled {
            return Err("未能确认 OEM 任务状态".into());
        }
    }
    Ok(())
}

fn set_oem_tasks(tasks: &[SavedOemTask], enabled: bool) -> Vec<String> {
    use windows::core::BSTR;

    let mut failures = Vec::new();
    if !tasks.is_empty() {
        let res = autostart::with_task_service(|service| {
            let root = unsafe { service.GetFolder(&BSTR::from(r"\")) }
                .map_err(|e| format!("GetFolder(\\) failed: {e}"))?;
            for task in tasks {
                if let Err(e) = set_task_enabled_by_path(&root, task, enabled) {
                    failures.push(format!("task {}: {e}", task.path));
                }
            }
            Ok(())
        });
        if let Err(e) = res {
            for task in tasks {
                failures.push(format!("task {}: {e}", task.path));
            }
        }
    }
    failures
}

fn kill_oem_processes_native(service_pids: &HashSet<u32>) -> Vec<String> {
    let mut target_pids = Vec::new();
    let mut names = Vec::new();
    for (pid, name) in snapshot_processes() {
        // An unreadable or pre-disabled service must not be stopped indirectly.
        if pid <= 4 || pid == std::process::id() || service_pids.contains(&pid) {
            continue;
        }
        if !OEM_EXECUTABLES.contains(&name.as_str()) {
            continue;
        }
        let path = process_image_path_lower(pid);
        if matches_oem_process(OemPaths::system(), &name, &path) {
            target_pids.push(pid);
            names.push(format!("{name}({pid})"));
        }
    }
    if !target_pids.is_empty() {
        let _ = terminate_pids_and_wait(&target_pids, 1000);
    }
    names
}

struct RegistryKey(HKEY);

impl Drop for RegistryKey {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::System::Registry::RegCloseKey(self.0);
        }
    }
}

impl RegistryKey {
    fn open(root: HKEY, subkey: &str, write: bool) -> Result<Option<Self>, String> {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
        use windows::Win32::System::Registry::{RegOpenKeyExW, KEY_QUERY_VALUE, KEY_SET_VALUE};
        let mut key = HKEY::default();
        let sub = to_wide_null(subkey);
        let access = if write {
            KEY_QUERY_VALUE | KEY_SET_VALUE
        } else {
            KEY_QUERY_VALUE
        };
        let result = unsafe { RegOpenKeyExW(root, PCWSTR(sub.as_ptr()), 0, access, &mut key) };
        if result == ERROR_FILE_NOT_FOUND {
            Ok(None)
        } else if result.is_err() {
            Err(format!("RegOpenKeyExW({subkey}) failed: {result:?}"))
        } else {
            Ok(Some(Self(key)))
        }
    }

    // Only a confirmed missing value means "absent". A failed second read,
    // wrong type, truncated value or access denial must never mean that.
    fn read(&self, name: &str) -> Result<Option<(u32, Vec<u8>)>, String> {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
        use windows::Win32::System::Registry::RegQueryValueExW;

        let wide = to_wide_null(name);
        let mut ty = REG_VALUE_TYPE::default();
        let mut len = 0;
        let result = unsafe {
            RegQueryValueExW(
                self.0,
                PCWSTR(wide.as_ptr()),
                None,
                Some(&mut ty),
                None,
                Some(&mut len),
            )
        };
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if result.is_err() || len == 0 || len as usize > MAX_SNAPSHOT_BYTES {
            return Err(format!("无法完整读取 {name}：{result:?}，长度 {len}"));
        }
        let mut bytes = vec![0; len as usize];
        let original_type = ty;
        let result = unsafe {
            RegQueryValueExW(
                self.0,
                PCWSTR(wide.as_ptr()),
                None,
                Some(&mut ty),
                Some(bytes.as_mut_ptr()),
                Some(&mut len),
            )
        };
        if result.is_err() || ty != original_type || len as usize != bytes.len() {
            return Err(format!("读取 {name} 失败或内容已变更：{result:?}"));
        }
        Ok(Some((ty.0, bytes)))
    }
}

fn decode_string(bytes: &[u8]) -> Result<String, String> {
    let mut words: Vec<_> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    if bytes.len() % 2 != 0 || words.pop() != Some(0) || words.contains(&0) {
        return Err("注册表字符串不完整或含有内嵌空字符".into());
    }
    String::from_utf16(&words).map_err(|e| e.to_string())
}

fn read_snapshot_string(root: HKEY, subkey: &str, name: &str) -> Result<Option<String>, String> {
    let Some(key) = RegistryKey::open(root, subkey, false)? else {
        return Ok(None);
    };
    key.read(name)?
        .map(|(ty, bytes)| {
            if ty != REG_SZ.0 {
                return Err(format!("恢复记录 {name} 的注册表类型无效"));
            }
            decode_string(&bytes).map_err(|e| format!("{name}: {e}"))
        })
        .transpose()
}

fn scan_oem_run_keys_native() -> Vec<SavedRunValue> {
    use windows::core::PWSTR;
    use windows::Win32::System::Registry::RegEnumValueW;

    let mut saved = Vec::new();
    for (root_name, root, subkey) in [
        ("HKLM", HKEY_LOCAL_MACHINE, RUN_SUBKEY),
        ("HKLM", HKEY_LOCAL_MACHINE, WOW_RUN_SUBKEY),
        ("HKCU", HKEY_CURRENT_USER, RUN_SUBKEY),
    ] {
        let Ok(Some(key)) = RegistryKey::open(root, subkey, false) else {
            continue;
        };
        let mut buf = vec![0u16; 16_384];
        for index in 0u32.. {
            let mut len = buf.len() as u32;
            let result = unsafe {
                RegEnumValueW(
                    key.0,
                    index,
                    PWSTR(buf.as_mut_ptr()),
                    &mut len,
                    None,
                    None,
                    None,
                    None,
                )
            };
            if result.is_err() {
                break;
            }
            let Ok(name) = String::from_utf16(&buf[..len as usize]) else {
                continue;
            };
            if !known_oem_entry(&name) {
                continue;
            }
            let Ok(Some((reg_type, bytes))) = key.read(&name) else {
                continue;
            };
            let Ok(value) = decode_string(&bytes) else {
                continue;
            };
            let run = SavedRunValue {
                root: root_name.into(),
                subkey: subkey.into(),
                name,
                reg_type,
                value,
            };
            if run.valid(OemPaths::system()) {
                saved.push(run);
            }
        }
    }
    saved
}

fn run_change_required(
    saved: &(u32, Vec<u8>),
    current: Option<&(u32, Vec<u8>)>,
    restore: bool,
) -> Result<bool, String> {
    if current.is_some_and(|v| v != saved) {
        return Err("启动项已更改，已保留当前设置".into());
    }
    Ok(current.is_some() != restore)
}

fn change_run_value(rv: &SavedRunValue, restore: bool) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{RegDeleteValueW, RegSetValueExW};

    if !rv.valid(OemPaths::system()) {
        return Err("无效的 OEM 启动项".into());
    }
    let root = match rv.root.as_str() {
        "HKLM" => HKEY_LOCAL_MACHINE,
        "HKCU" => HKEY_CURRENT_USER,
        _ => return Err("无效的启动项根键".into()),
    };
    let key = RegistryKey::open(root, &rv.subkey, true)?.ok_or("Run 注册表项不存在")?;
    let bytes: Vec<u8> = to_wide_null(&rv.value)
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect();
    let saved = (rv.reg_type, bytes);
    let current = key.read(&rv.name)?;
    if !run_change_required(&saved, current.as_ref(), restore)? {
        return Ok(());
    }
    let name = to_wide_null(&rv.name);
    let result = unsafe {
        if restore {
            RegSetValueExW(
                key.0,
                PCWSTR(name.as_ptr()),
                0,
                REG_VALUE_TYPE(rv.reg_type),
                Some(&saved.1),
            )
        } else {
            RegDeleteValueW(key.0, PCWSTR(name.as_ptr()))
        }
    };
    if result.is_err() || key.read(&rv.name)? != restore.then_some(saved) {
        return Err(format!("未能确认启动项状态：{result:?}"));
    }
    Ok(())
}
struct ScHandleGuard(windows_sys::Win32::System::Services::SC_HANDLE);
impl Drop for ScHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::System::Services::CloseServiceHandle(self.0);
            }
        }
    }
}

fn query_service_config_info(
    hsvc: windows_sys::Win32::System::Services::SC_HANDLE,
) -> Option<(u32, String)> {
    use windows_sys::Win32::System::Services::{QueryServiceConfigW, QUERY_SERVICE_CONFIGW};
    let mut needed = 0u32;
    unsafe {
        QueryServiceConfigW(hsvc, std::ptr::null_mut(), 0, &mut needed);
    }
    if (needed as usize) < std::mem::size_of::<QUERY_SERVICE_CONFIGW>() {
        return None;
    }
    let mut buf = vec![0usize; (needed as usize).div_ceil(std::mem::size_of::<usize>())];
    let ok = unsafe {
        QueryServiceConfigW(
            hsvc,
            buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>(),
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let cfg = unsafe { &*buf.as_ptr().cast::<QUERY_SERVICE_CONFIGW>() };
    if cfg.dwServiceType & windows_sys::Win32::System::Services::SERVICE_WIN32 == 0 {
        return None;
    }
    Some((cfg.dwStartType, wider_to_string(cfg.lpBinaryPathName)))
}

fn snapshot_service(
    paths: &OemPaths,
    name: &str,
    start: u32,
    image_path: &str,
    previous: Option<&SavedOemService>,
    mut read: impl FnMut(&str) -> Result<Option<(u32, Vec<u8>)>, String>,
) -> Result<Option<SavedOemService>, String> {
    if !OEM_SERVICES.contains(&name.to_ascii_lowercase().as_str())
        || !paths.command(image_path, true)
    {
        return Ok(None);
    }
    let orig_start_type = match start {
        SERVICE_AUTO_START | SERVICE_DEMAND_START => start,
        SERVICE_DISABLED => match previous {
            Some(saved) => saved.orig_start_type,
            None => return Ok(None),
        },
        _ => return Ok(None),
    };
    let failure_actions_hex = match read("FailureActions")? {
        Some((ty, bytes)) if ty == REG_BINARY.0 && !bytes.is_empty() => Some(bytes_to_hex(&bytes)),
        Some(_) => return Err("无效的 FailureActions".into()),
        None => None,
    };
    let failure_actions_flag = match read("FailureActionsOnNonCrashFailures")? {
        Some((ty, bytes)) if ty == REG_DWORD.0 => {
            let bytes = bytes
                .try_into()
                .map_err(|_| "无效的 FailureActionsOnNonCrashFailures")?;
            Some(u32::from_le_bytes(bytes))
        }
        Some(_) => return Err("无效的 FailureActionsOnNonCrashFailures".into()),
        None => None,
    };
    let saved = SavedOemService {
        name: name.into(),
        image_path: image_path.into(),
        orig_start_type,
        had_failure_actions: failure_actions_hex.is_some(),
        failure_actions_hex,
        failure_actions_flag,
    };
    if !saved.valid(paths) || previous.is_some_and(|old| old != &saved) {
        return Err("服务配置与原快照不符，已保留当前设置".into());
    }
    Ok(Some(saved))
}

fn service_snapshot_from_registry(
    name: &str,
    start: u32,
    image: &str,
    previous: Option<&SavedOemService>,
) -> Result<Option<SavedOemService>, String> {
    let subkey = format!(r"SYSTEM\CurrentControlSet\Services\{name}");
    let key = RegistryKey::open(HKEY_LOCAL_MACHINE, &subkey, false)?.ok_or("找不到服务注册表项")?;
    if key.read("Start")? != Some((REG_DWORD.0, start.to_le_bytes().to_vec())) {
        return Err("服务启动类型与注册表不一致".into());
    }
    snapshot_service(OemPaths::system(), name, start, image, previous, |value| {
        key.read(value)
    })
}

struct ServiceScan {
    snapshots: Vec<SavedOemService>,
    service_pids: HashSet<u32>,
}

fn capture_oem_services_snapshot(history: &[SavedOemService]) -> Result<ServiceScan, String> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Services::{
        EnumServicesStatusExW, OpenSCManagerW, OpenServiceW, ENUM_SERVICE_STATUS_PROCESSW,
        SC_ENUM_PROCESS_INFO, SC_MANAGER_CONNECT, SC_MANAGER_ENUMERATE_SERVICE,
        SERVICE_QUERY_CONFIG, SERVICE_STATE_ALL, SERVICE_WIN32,
    };

    let scm_raw = unsafe {
        OpenSCManagerW(
            std::ptr::null(),
            std::ptr::null(),
            SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE,
        )
    };
    if scm_raw.is_null() {
        return Err(format!("OpenSCManagerW failed: {}", unsafe {
            GetLastError()
        }));
    }
    let _scm = ScHandleGuard(scm_raw);
    let mut bytes_needed = 0u32;
    let mut services_returned = 0u32;
    let mut resume_handle = 0u32;
    unsafe {
        EnumServicesStatusExW(
            scm_raw,
            SC_ENUM_PROCESS_INFO,
            SERVICE_WIN32,
            SERVICE_STATE_ALL,
            std::ptr::null_mut(),
            0,
            &mut bytes_needed,
            &mut services_returned,
            &mut resume_handle,
            std::ptr::null(),
        );
    }
    if bytes_needed == 0 {
        return Err("无法确认当前服务列表，已取消接管".into());
    }
    let mut buf = vec![0usize; (bytes_needed as usize).div_ceil(std::mem::size_of::<usize>())];
    resume_handle = 0;
    let ok = unsafe {
        EnumServicesStatusExW(
            scm_raw,
            SC_ENUM_PROCESS_INFO,
            SERVICE_WIN32,
            SERVICE_STATE_ALL,
            buf.as_mut_ptr().cast(),
            bytes_needed,
            &mut bytes_needed,
            &mut services_returned,
            &mut resume_handle,
            std::ptr::null(),
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(format!("EnumServicesStatusExW failed: err={err}"));
    }

    let entries = unsafe {
        std::slice::from_raw_parts(
            buf.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>(),
            services_returned as usize,
        )
    };

    let mut scan = ServiceScan {
        snapshots: Vec::new(),
        service_pids: HashSet::new(),
    };
    for entry in entries {
        scan.service_pids
            .insert(entry.ServiceStatusProcess.dwProcessId);
        let name = wider_to_string(entry.lpServiceName);
        if !OEM_SERVICES.contains(&name.to_ascii_lowercase().as_str()) {
            continue;
        }
        let wname = to_wide_null(&name);
        let hsvc = unsafe { OpenServiceW(scm_raw, wname.as_ptr(), SERVICE_QUERY_CONFIG) };
        if hsvc.is_null() {
            install_log(&format!("Skipping unreadable service {name}"));
            continue;
        }
        let _svc = ScHandleGuard(hsvc);
        let Some((start, image)) = query_service_config_info(hsvc) else {
            install_log(&format!("Skipping unknown start type for {name}"));
            continue;
        };
        // A disabled service can be verified against an old record during restore,
        // but it must never be included in a new takeover pass.
        if !matches!(start, SERVICE_AUTO_START | SERVICE_DEMAND_START) {
            continue;
        }
        let previous = history.iter().find(|s| s.name.eq_ignore_ascii_case(&name));
        match service_snapshot_from_registry(&name, start, &image, previous) {
            Ok(Some(saved)) => scan.snapshots.push(saved),
            Ok(None) => {}
            Err(e) => install_log(&format!("Skipping service {name}: {e}")),
        }
    }
    Ok(scan)
}

fn change_service(saved: &SavedOemService, restore: bool) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_NOT_ACTIVE,
    };
    use windows_sys::Win32::System::Services::{
        ChangeServiceConfigW, ControlService, OpenSCManagerW, OpenServiceW, StartServiceW,
        SC_MANAGER_CONNECT, SERVICE_CHANGE_CONFIG, SERVICE_CONTROL_STOP, SERVICE_NO_CHANGE,
        SERVICE_QUERY_CONFIG, SERVICE_START, SERVICE_STATUS, SERVICE_STOP,
    };

    if !saved.valid(OemPaths::system()) {
        return Err("无效的 OEM 服务快照".into());
    }
    let scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    if scm.is_null() {
        return Err(format!("OpenSCManagerW err={}", unsafe { GetLastError() }));
    }
    let _scm = ScHandleGuard(scm);
    let mut access = SERVICE_QUERY_CONFIG | SERVICE_CHANGE_CONFIG;
    if !restore {
        access |= SERVICE_STOP;
    } else if saved.orig_start_type == SERVICE_AUTO_START {
        access |= SERVICE_START;
    }
    let name = to_wide_null(&saved.name);
    let hsvc = unsafe { OpenServiceW(scm, name.as_ptr(), access) };
    if hsvc.is_null() {
        return Err(format!("OpenServiceW err={}", unsafe { GetLastError() }));
    }
    let _svc = ScHandleGuard(hsvc);
    let (start, image) = query_service_config_info(hsvc).ok_or("无法核实服务标识")?;
    if service_snapshot_from_registry(&saved.name, start, &image, Some(saved))?.is_none() {
        return Err("服务标识或启动类型已更改".into());
    }

    // Disable through SCM before requesting a stop. Never clear, synthesize
    // or replay FailureActions, and never force a denied SCM write via HKLM.
    let target = if restore {
        saved.orig_start_type
    } else {
        SERVICE_DISABLED
    };
    if start != target {
        let ok = unsafe {
            ChangeServiceConfigW(
                hsvc,
                SERVICE_NO_CHANGE,
                target,
                SERVICE_NO_CHANGE,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if ok == 0 {
            return Err(format!("ChangeServiceConfigW err={}", unsafe {
                GetLastError()
            }));
        }
        let (now, image) = query_service_config_info(hsvc).ok_or("无法确认服务启动类型")?;
        if now != target
            || service_snapshot_from_registry(&saved.name, now, &image, Some(saved))?.is_none()
        {
            return Err("无法确认服务修改结果".into());
        }
    }
    if !restore {
        let mut status = unsafe { std::mem::zeroed::<SERVICE_STATUS>() };
        if unsafe { ControlService(hsvc, SERVICE_CONTROL_STOP, &mut status) } == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_SERVICE_NOT_ACTIVE {
                return Err(format!("ControlService err={err}"));
            }
        }
    } else if target == SERVICE_AUTO_START
        && unsafe { StartServiceW(hsvc, 0, std::ptr::null()) } == 0
    {
        let err = unsafe { GetLastError() };
        if err != ERROR_SERVICE_ALREADY_RUNNING {
            return Err(format!("StartServiceW err={err}"));
        }
    }
    Ok(())
}

fn restore_record(
    record: &OemTakeoverRecord,
    tasks: impl FnOnce(&[SavedOemTask]) -> Vec<String>,
    mut run: impl FnMut(&SavedRunValue) -> Result<(), String>,
    mut service: impl FnMut(&SavedOemService) -> Result<(), String>,
    clear: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let mut failures = tasks(&record.tasks);
    for rv in &record.run_values {
        if let Err(e) = run(rv) {
            failures.push(format!("run {}\\{}\\{}: {e}", rv.root, rv.subkey, rv.name));
        }
    }
    for svc in &record.services {
        if let Err(e) = service(svc) {
            failures.push(format!("service {}: {e}", svc.name));
        }
    }
    // Idempotent retries use exactly the original record. Even a successful
    // subset must never replace the only complete backup.
    if !failures.is_empty() {
        return Err(format!(
            "部分 OEM 组件恢复失败，已保留完整记录：{}",
            failures.join("；")
        ));
    }
    clear()
}

// All callers hold the machine-wide control guard through the operation.
fn set_osd_server_enabled(enabled: bool) -> Result<(), String> {
    if !enabled {
        return take_over_components(false);
    }
    // Prevent a delayed startup pass from undoing a manual restore or retry.
    if crate::features::pc_manager_compat::read_mode() == "full" {
        crate::features::pc_manager_compat::set_mode("auto")?;
    }
    let Some(record) = load_takeover_record()? else {
        return ensure_no_legacy_records();
    };
    restore_record(
        &record,
        |tasks| set_oem_tasks(tasks, true),
        |rv| change_run_value(rv, true),
        |svc| change_service(svc, true),
        || {
            ensure_no_legacy_records()?;
            if load_takeover_record()?.as_ref() != Some(&record) {
                return Err("OEM 恢复记录已变更，已暂停清理".into());
            }
            registry::set_string(HKEY_LOCAL_MACHINE, RECOVERY_KEY, OEM_TAKEOVER_KEY, None)?;
            if load_takeover_record()?.is_some() {
                return Err("未能清除已恢复的 OEM 记录".into());
            }
            Ok(())
        },
    )?;
    install_log("Restored OEM OSD & PC Manager components");
    Ok(())
}

fn persist_before_takeover(
    record: &OemTakeoverRecord,
    tasks: &[SavedOemTask],
    runs: &[SavedRunValue],
    services: &[SavedOemService],
    save: impl FnOnce(&OemTakeoverRecord) -> Result<(), String>,
) -> Result<(), String> {
    // A rediscovered name is not permission to remove a different value or
    // disable a replacement task using the first installation's snapshot.
    for task in tasks {
        if !record.tasks.contains(task) {
            return Err(format!("任务 {} 的标识已更改，已取消接管", task.path));
        }
    }
    for rv in runs {
        if !record.run_values.contains(rv) {
            return Err(format!("启动项 {} 的内容已更改，已取消接管", rv.name));
        }
    }
    for svc in services {
        if !record.services.contains(svc) {
            return Err(format!("服务 {} 缺少完整快照，已取消接管", svc.name));
        }
    }
    if !tasks.is_empty() || !runs.is_empty() || !services.is_empty() {
        save(record)?;
    }
    Ok(())
}

fn take_over_components(at_startup: bool) -> Result<(), String> {
    use crate::features::pc_manager_compat::{read_mode, set_mode};
    let mode = read_mode();
    ensure_no_legacy_records()?;
    let mut record = load_takeover_record()?.unwrap_or_default();
    let tasks = scan_enabled_oem_scheduled_tasks_com();
    let runs = scan_oem_run_keys_native();
    let scan = capture_oem_services_snapshot(&record.services)?;
    merge_takeover_record(
        &mut record,
        tasks.clone(),
        runs.clone(),
        scan.snapshots.clone(),
    );
    if record.run_values.iter().any(|rv| rv.root == "HKCU") {
        record.user_sid = Some(current_sid()?);
    }
    if (at_startup && mode != "full") || read_mode() != mode {
        return Err("兼容模式已更改，取消接管".into());
    }
    persist_before_takeover(
        &record,
        &tasks,
        &runs,
        &scan.snapshots,
        save_takeover_record,
    )?;
    if read_mode() != mode {
        return Err("兼容模式已更改，取消接管".into());
    }
    if !at_startup {
        set_mode("full")?;
    }

    let mut failures = set_oem_tasks(&tasks, false);
    for svc in &scan.snapshots {
        if let Err(e) = change_service(svc, false) {
            failures.push(format!("service {}: {e}", svc.name));
        }
    }
    for rv in &runs {
        if let Err(e) = change_run_value(rv, false) {
            failures.push(format!("run {}: {e}", rv.name));
        }
    }
    let mut killed = kill_oem_processes_native(&scan.service_pids);
    if !scan.snapshots.is_empty() {
        std::thread::sleep(std::time::Duration::from_millis(120));
        killed.extend(kill_oem_processes_native(&scan.service_pids));
    }
    killed.sort();
    killed.dedup();
    if !killed.is_empty() {
        install_log(&format!("Killed OEM processes: {}", killed.join(";")));
    }
    if !failures.is_empty() {
        let msg = format!("部分 OEM 组件接管失败：{}", failures.join("；"));
        install_log(&msg);
        return Err(msg);
    }
    install_log("Finished OEM takeover attempt");
    Ok(())
}

fn is_installed_running() -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED};
    use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_ACCESS_RIGHTS};
    let name: Vec<u16> = "Local\\MagicDeckSingleInstance"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    unsafe {
        match OpenMutexW(
            SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0000),
            false,
            PCWSTR(name.as_ptr()),
        ) {
            Ok(h) if !h.is_invalid() => {
                let _ = CloseHandle(h);
                true
            }
            Err(e) => e.code() == ERROR_ACCESS_DENIED.into(),
            _ => false,
        }
    }
}

pub fn launch_installed() {
    // Prefer starting through the elevated Scheduled Task (admin rights, zero UAC prompt)
    if autostart::try_run_task() {
        // Verify via process list (works across UAC integrity levels, unlike OpenEventW)
        for _ in 0..14 {
            std::thread::sleep(std::time::Duration::from_millis(150));
            if is_installed_running() {
                return;
            }
        }
    }
    let dst = installed_exe();
    if !dst.exists() {
        return;
    }
    // Fallback: start elevated via ShellExecuteW("runas"), or plain spawn if declined
    let exe_w: Vec<u16> = dst.to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let verb_w: Vec<u16> = "runas".encode_utf16().chain(Some(0)).collect();
    let h = unsafe {
        windows::Win32::UI::Shell::ShellExecuteW(
            None,
            windows::core::PCWSTR(verb_w.as_ptr()),
            windows::core::PCWSTR(exe_w.as_ptr()),
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::null(),
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        )
    };
    if (h.0 as isize) <= 32 {
        let _ = std::process::Command::new(&dst).spawn();
    }
}

pub fn open_installed_main_window() {
    if crate::native::win32::signal_show_event("Local\\MagicDeckShow") {
        return;
    }
    let dst = installed_exe();
    if !dst.exists() {
        return;
    }
    let exe_w: Vec<u16> = dst.to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let verb_w: Vec<u16> = "runas".encode_utf16().chain(Some(0)).collect();
    let h = unsafe {
        windows::Win32::UI::Shell::ShellExecuteW(
            None,
            windows::core::PCWSTR(verb_w.as_ptr()),
            windows::core::PCWSTR(exe_w.as_ptr()),
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::null(),
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        )
    };
    if (h.0 as isize) <= 32 {
        let _ = std::process::Command::new(&dst).spawn();
    }
}

pub(crate) const EXIT_OEM_RESTORE_REQUIRED: u32 = 202;

pub(crate) fn elevated_uninstall_result(code: u32) -> Result<(), String> {
    match code {
        0 => Ok(()),
        EXIT_OEM_RESTORE_REQUIRED => Err(
            "卸载已中止。未能确认官方组件已恢复，设置与恢复记录已保留。请检查安装日志并使用原接管账户重试。".into(),
        ),
        _ => Err(format!("卸载失败（退出码 {code}）")),
    }
}

pub fn uninstall_local(keep_settings: bool, reset_charge_limit: bool) -> Result<(), String> {
    let _guard = oem_control_guard()?;
    uninstall_after_restore(|| set_osd_server_enabled(true), || {
        uninstall_restored(keep_settings, reset_charge_limit)
    })
    .map_err(|e| {
        install_log(&format!("Uninstall stopped: {e}"));
        e
    })
}

fn uninstall_after_restore(
    restore: impl FnOnce() -> Result<(), String>,
    cleanup: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    restore().map_err(|e| format!("卸载已中止，请先恢复官方组件。{e}"))?;
    cleanup()
}

fn uninstall_restored(keep_settings: bool, reset_charge_limit: bool) -> Result<(), String> {
    stop_running_instances(4000);
    if reset_charge_limit {
        let _ = charge_limit::apply_preset("Off");
    }
    let _ = autostart::set_enabled(false);
    remove_start_menu_shortcut();
    remove_desktop_shortcut();
    remove_uninstall_entry();

    let temp_drivers = std::env::temp_dir().join("MagicDeckDrivers");
    let _ = std::fs::remove_dir_all(&temp_drivers);

    let local_dir = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("MagicDeck");

    if !keep_settings {
        let _ = std::process::Command::new("reg")
            .args(["delete", r"HKCU\Software\MagicDeck", "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }

    let dir = install_dir();
    let mut dir_with_sep = dir.to_string_lossy().into_owned();
    if !dir_with_sep.ends_with('\\') {
        dir_with_sep.push('\\');
    }
    let esc = |p: &PathBuf| p.to_string_lossy().replace('\'', "''");
    let dir_ps = esc(&dir);
    let dir_prefix_ps = dir_with_sep.replace('\'', "''");
    let local_ps = esc(&local_dir);
    let temp_ps = esc(&temp_drivers);

    let mut script = format!(
        "$dir='{dir_ps}';$dirPrefix='{dir_prefix_ps}';$local='{local_ps}';$tmp='{temp_ps}';\
         for($i=0;$i -lt 120;$i++){{\
           $p=Get-Process -Name 'MagicDeck' -ErrorAction SilentlyContinue | Where-Object {{ $_.Path -and $_.Path.StartsWith($dirPrefix,[StringComparison]::OrdinalIgnoreCase) }};\
           if(-not $p){{break}};\
           Start-Sleep -Milliseconds 500\
         }};\
         Start-Sleep -Milliseconds 300;\
         Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction SilentlyContinue;\
         Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue;\
         Remove-Item -LiteralPath $local -Recurse -Force -ErrorAction SilentlyContinue;"
    );
    if !keep_settings {
        script.push_str(
            "Remove-Item -Path 'HKCU:\\Software\\MagicDeck' -Recurse -Force -ErrorAction SilentlyContinue;",
        );
    }

    let _ = std::process::Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
        .current_dir(std::env::temp_dir())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();

    Ok(())
}

fn register_uninstall_entry(exe: &PathBuf) -> Result<(), String> {
    let exe_str = exe.to_string_lossy().to_string();
    let dir_str = install_dir().to_string_lossy().to_string();
    let version = env!("CARGO_PKG_VERSION");

    for (name, val) in [
        ("DisplayName", "MagicDeck"),
        ("DisplayVersion", version),
        ("Publisher", "MagicDeck"),
        ("InstallLocation", &dir_str),
        ("DisplayIcon", &exe_str),
        ("UninstallString", &format!("\"{exe_str}\" --uninstall")),
    ] {
        let _ = std::process::Command::new("reg")
            .args([
                "add",
                &format!(r"HKLM\{UNINSTALL_KEY}"),
                "/v",
                name,
                "/t",
                "REG_SZ",
                "/d",
                val,
                "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    Ok(())
}

fn remove_uninstall_entry() {
    let _ = std::process::Command::new("reg")
        .args(["delete", &format!(r"HKLM\{UNINSTALL_KEY}"), "/f"])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

fn shortcut_path() -> PathBuf {
    let pd = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
    PathBuf::from(pd)
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("MagicDeck.lnk")
}

fn remove_legacy_tray_shortcuts() {
    if let Ok(appdata) = std::env::var("APPDATA") {
        let dir = PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("MagicDeck");
        let _ = std::fs::remove_dir_all(dir);
    }
    let pd = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
    let _ = std::fs::remove_dir_all(
        PathBuf::from(pd)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("MagicDeck"),
    );
}

fn create_start_menu_shortcut(exe: &PathBuf) {
    remove_legacy_tray_shortcuts();
    let mui_val = format!("{}.FriendlyAppName", exe.to_string_lossy());
    let _ = registry::write_hkcu_string(
        r"Software\Classes\Local Settings\Software\Microsoft\Windows\Shell\MuiCache",
        &mui_val,
        None,
    );
    let lnk = shortcut_path().to_string_lossy().replace('\'', "''");
    let target = exe.to_string_lossy().replace('\'', "''");
    let ps = format!(
        "$s=(New-Object -ComObject WScript.Shell).CreateShortcut('{lnk}');$s.TargetPath='{target}';$s.Save()"
    );
    let _ = std::process::Command::new(crate::native::win32::system32_powershell())
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

fn create_desktop_shortcut(exe: &PathBuf) {
    let target_s = exe.to_string_lossy().replace('\'', "''");
    let ps = format!(
        "$desk=[Environment]::GetFolderPath('Desktop');if($desk){{$lnk=Join-Path $desk 'MagicDeck.lnk';$s=(New-Object -ComObject WScript.Shell).CreateShortcut($lnk);$s.TargetPath='{target_s}';$s.Save()}}"
    );
    let _ = std::process::Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

fn remove_desktop_shortcut() {
    if let Some(shell_desk) = registry::read_hkcu_string(
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders",
        "Desktop",
    ) {
        let up = std::env::var("USERPROFILE").unwrap_or_default();
        let expanded = shell_desk.replace("%USERPROFILE%", &up);
        let _ = std::fs::remove_file(PathBuf::from(expanded).join("MagicDeck.lnk"));
    }
    if let Ok(up) = std::env::var("USERPROFILE") {
        let _ = std::fs::remove_file(PathBuf::from(up).join("Desktop").join("MagicDeck.lnk"));
    }
    if let Ok(pub_dir) = std::env::var("PUBLIC") {
        let _ = std::fs::remove_file(PathBuf::from(pub_dir).join("Desktop").join("MagicDeck.lnk"));
    }
}

fn remove_start_menu_shortcut() {
    let _ = std::fs::remove_file(shortcut_path());
    remove_legacy_tray_shortcuts();
    if let Ok(appdata) = std::env::var("APPDATA") {
        let user_lnk = PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("MagicDeck.lnk");
        let _ = std::fs::remove_file(user_lnk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> OemPaths {
        OemPaths {
            program_files: r"c:\program files".into(),
            program_files_x86: r"c:\program files (x86)".into(),
            system_dir: r"c:\windows\system32".into(),
        }
    }

    fn fixture() -> OemTakeoverRecord {
        OemTakeoverRecord {
            version: OEM_TAKEOVER_VERSION,
            user_sid: None,
            tasks: vec![SavedOemTask {
                path: r"\HONOR\HnUpdateCheck".into(),
                executable: r"C:\Program Files\HONOR\HnUpdateService\HnUpdateClient.exe".into(),
                arguments: "--check".into(),
                working_dir: String::new(),
                user: "SYSTEM".into(),
                group: String::new(),
                logon: 5,
                run_level: 1,
            }],
            run_values: vec![SavedRunValue {
                root: "HKLM".into(),
                subkey: r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run".into(),
                name: "HonorPCManager".into(),
                reg_type: 2,
                value: r"%ProgramFiles%\HONOR\PCManager\PCManager.exe".into(),
            }],
            services: vec![SavedOemService {
                name: "OSDServer".into(),
                image_path: r"C:\Windows\system32\RPC\OSD\osdservice.exe".into(),
                orig_start_type: 2,
                had_failure_actions: true,
                failure_actions_hex: Some("8051010000000000".into()),
                failure_actions_flag: Some(1),
            }],
        }
    }

    #[test]
    fn service_snapshot_requires_complete_data_or_verified_history() {
        let paths = paths();
        let old = fixture().services.remove(0);
        let capture = |start, previous: Option<&SavedOemService>| {
            snapshot_service(
                &paths,
                &old.name,
                start,
                &old.image_path,
                previous,
                |name| match name {
                    "FailureActions" => Ok(Some((
                        REG_BINARY.0,
                        hex_to_bytes(old.failure_actions_hex.as_ref().unwrap()).unwrap(),
                    ))),
                    "FailureActionsOnNonCrashFailures" => {
                        Ok(Some((REG_DWORD.0, 1u32.to_le_bytes().to_vec())))
                    }
                    _ => panic!("unexpected read"),
                },
            )
        };
        assert_eq!(capture(u32::MAX, None).unwrap(), None);
        assert_eq!(capture(SERVICE_DISABLED, None).unwrap(), None);
        assert_eq!(
            capture(SERVICE_AUTO_START, None).unwrap().as_ref(),
            Some(&old)
        );
        assert_eq!(
            capture(SERVICE_DISABLED, Some(&old)).unwrap().as_ref(),
            Some(&old)
        );
        assert!(capture(SERVICE_DEMAND_START, Some(&old)).is_err());
        let mut stale = old.clone();
        stale.image_path = r"C:\Windows\System32\RPC\OSD\osdserver.exe".into();
        assert!(capture(SERVICE_DISABLED, Some(&stale)).is_err());
        for failed in ["FailureActions", "FailureActionsOnNonCrashFailures"] {
            let result = snapshot_service(&paths, &old.name, 2, &old.image_path, None, |name| {
                if name == failed {
                    Err("access denied".into())
                } else {
                    Ok(None)
                }
            });
            assert!(result.is_err());
        }
        for bytes in [vec![], vec![1], 2u32.to_le_bytes().to_vec()] {
            assert!(
                snapshot_service(&paths, &old.name, 2, &old.image_path, None, |name| {
                    if name == "FailureActions" {
                        Ok(None)
                    } else {
                        Ok(Some((REG_DWORD.0, bytes.clone())))
                    }
                })
                .is_err()
            );
        }
    }

    #[test]
    fn oem_service_policy_protects_magicdeck_and_system_critical_services() {
        let mut saved = fixture().services.remove(0);
        for name in [
            "MagicDeck",
            "hns",
            "GuardService",
            "HiSuiteService",
            "Spooler",
            "HONOROther",
            "OSDServer\0suffix",
            r"OSDServer\Other",
        ] {
            saved.name = name.into();
            assert!(!saved.valid(&paths()), "{name}");
        }
        saved.name = "OSDServer".into();
        saved.image_path = r"C:\Windows\System32\svchost.exe".into();
        assert!(!saved.valid(&paths()));
    }

    #[test]
    fn oem_service_policy_catches_safe_honor_and_huawei_pc_manager_services() {
        let mut saved = fixture().services.remove(0);
        for (name, image) in [
            ("OSDServer", r"C:\Windows\system32\RPC\OSD\osdservice.exe"),
            (
                "MBAMainService",
                r#""C:\Program Files\HONOR\BasicService\PCManagerMainService.exe" -s"#,
            ),
            (
                "HnUpdateService",
                r#""C:\Program Files\HONOR\HnUpdateService\HnUpdateService.exe""#,
            ),
            (
                "HwPCCoreService",
                r#""C:\Program Files\Huawei\PCManager\HwPCCoreService.exe""#,
            ),
        ] {
            saved.name = name.into();
            saved.image_path = image.into();
            assert!(saved.valid(&paths()), "{name}");
        }
    }

    #[test]
    fn oem_process_and_task_policies_protect_magicdeck_and_catch_oem() {
        let roots = paths();
        assert!(!matches_oem_process(
            &roots,
            "MagicDeck.exe",
            r"C:\Program Files\MagicDeck\MagicDeck.exe"
        ));
        assert!(!matches_oem_process(
            &roots,
            "GuardService.exe",
            r"C:\Program Files\HONOR\GuardService\GuardService.exe"
        ));
        assert!(matches_oem_process(
            &roots,
            "HnUpdateService.exe",
            r"C:\Program Files\HONOR\HnUpdateService\HnUpdateService.exe"
        ));
        assert!(!matches_oem_process(&roots, "HnServiceMonitor.exe", ""));
        assert!(!matches_oem_process(
            &roots,
            "osdservice.exe",
            r"C:\Temp\osdservice.exe"
        ));
        assert!(!matches_oem_process(
            &roots,
            "helper.exe",
            r"C:\Program Files\HONOR\PCManager\helper.exe"
        ));
        let mut task = fixture().tasks.remove(0);
        assert!(task.valid(&paths()));
        task.executable = r"C:\Windows\System32\cmd.exe".into();
        assert!(!task.valid(&paths()));
        let mut task = fixture().tasks.remove(0);
        for path in [
            r"\MagicDeck",
            r"\Microsoft\HnUpdateCheck",
            r"\HONOR\..\HnUpdateCheck",
            r"\\HONOR\HnUpdateCheck",
            "HnUpdateCheck",
            r"\HONOR\OtherUpdateService",
            "\\HONOR\\HnUpdateCheck\0",
        ] {
            task.path = path.into();
            assert!(!task.valid(&paths()), "{path}");
        }
    }

    #[test]
    fn install_paths_use_magicdeck_naming() {
        assert!(installed_exe().ends_with("MagicDeck.exe"));
        assert!(shortcut_path().ends_with("MagicDeck.lnk"));
    }

    #[test]
    fn hex_roundtrip_and_validation() {
        let sample = vec![0x00u8, 0x0f, 0x1a, 0x7f, 0x80, 0xde, 0xad, 0xbe, 0xef, 0xff];
        let hex = bytes_to_hex(&sample);
        assert_eq!(hex, "000f1a7f80deadbeefff");
        assert_eq!(hex_to_bytes(&hex).unwrap(), sample);
        assert_eq!(hex_to_bytes("  000F1A7F  ").unwrap(), vec![0x00, 0x0f, 0x1a, 0x7f]);
        assert!(hex_to_bytes("").unwrap().is_empty());
        assert!(hex_to_bytes("abc").is_err());
        assert!(hex_to_bytes("zz").is_err());
    }

    #[test]
    fn oem_takeover_record_json_roundtrip() {
        let rec = fixture();
        let json = serde_json::to_string(&rec).unwrap();
        assert_eq!(decode_record(&json, &paths(), "A").unwrap(), rec);
        assert!(decode_record("", &paths(), "A").is_err());
        let mut incomplete = serde_json::to_value(&rec).unwrap();
        incomplete["services"][0]
            .as_object_mut()
            .unwrap()
            .remove("failure_actions_flag");
        assert!(decode_record(&incomplete.to_string(), &paths(), "A").is_err());
        assert!(decode_record(&json[..json.len() - 1], &paths(), "A").is_err());
        let mut wrong = rec.clone();
        wrong.version += 1;
        assert!(validate_record(&wrong, &paths(), "A").is_err());
        let mut duplicate = rec.clone();
        let mut svc = rec.services[0].clone();
        svc.name.make_ascii_lowercase();
        duplicate.services.push(svc);
        assert!(validate_record(&duplicate, &paths(), "A").is_err());
        for (had, hex) in [
            (true, None),
            (false, Some("00")),
            (true, Some("")),
            (true, Some("f")),
            (true, Some("zz")),
        ] {
            let mut rec = fixture();
            rec.services[0].had_failure_actions = had;
            rec.services[0].failure_actions_hex = hex.map(str::to_string);
            assert!(validate_record(&rec, &paths(), "A").is_err());
        }
        for start in [0, 1, 4, u32::MAX] {
            let mut rec = fixture();
            rec.services[0].orig_start_type = start;
            assert!(validate_record(&rec, &paths(), "A").is_err());
        }
    }

    #[test]
    fn oem_run_identity_requires_exact_hive_key_name_type_owner_and_executable() {
        let mut rec = fixture();
        rec.run_values[0].subkey = WOW_RUN_SUBKEY.into();
        assert!(validate_record(&rec, &paths(), "A").is_ok());
        rec.run_values[0].root = "HKCU".into();
        rec.user_sid = Some("A".into());
        assert!(validate_record(&rec, &paths(), "A").is_err());
        rec.run_values[0].subkey = RUN_SUBKEY.into();
        assert!(validate_record(&rec, &paths(), "A").is_ok());
        assert!(validate_record(&rec, &paths(), "B").is_err());
        let mut rv = rec.run_values.remove(0);
        for cmd in [
            r"C:\Windows\cmd.exe /c C:\Program Files\HONOR\PCManager\PCManager.exe",
            r"%ProgramFiles%\HONOR\PCManagerFake\PCManager.exe",
            r"%ProgramFiles%\HONOR\PCManager\..\PCManager.exe",
            r"C:\Users\user\HONOR\PCManager\PCManager.exe",
            r#""C:\Program Files\HONOR\PCManager\PCManager.exe".bad"#,
            r"%ProgramFiles%\HONOR\PCManager\cmd.exe",
            "%ProgramFiles%\\HONOR\\PCManager\\PCManager.exe\0evil",
        ] {
            rv.value = cmd.into();
            assert!(!rv.valid(&paths()), "{cmd}");
        }
        rv.value = r#""C:\Program Files\HONOR\PCManager\PCManager.exe" --tray"#.into();
        rv.reg_type = REG_SZ.0;
        assert!(rv.valid(&paths()));
        rv.reg_type = REG_DWORD.0;
        assert!(!rv.valid(&paths()));
        rv.reg_type = REG_SZ.0;
        rv.name = "Other".into();
        assert!(!rv.valid(&paths()));
        rv.name = "HonorPCManager".into();
        rv.subkey.push_str("Once");
        assert!(!rv.valid(&paths()));
    }

    #[test]
    fn oem_changed_targets_are_never_overwritten_on_retry() {
        let task = fixture().tasks.remove(0);
        let mut replacement = task.clone();
        replacement.arguments = "--different".into();
        assert!(task.verify_live(&replacement).is_err());
        replacement = task.clone();
        replacement.user = "OtherUser".into();
        assert!(task.verify_live(&replacement).is_err());
        assert!(task.verify_live(&task).is_ok());

        let saved = (REG_SZ.0, vec![65, 0, 0, 0]);
        for restore in [false, true] {
            let other_type = (REG_EXPAND_SZ.0, saved.1.clone());
            let other_data = (REG_SZ.0, vec![66, 0, 0, 0]);
            assert!(run_change_required(&saved, Some(&other_type), restore).is_err());
            assert!(run_change_required(&saved, Some(&other_data), restore).is_err());
            assert_eq!(
                run_change_required(&saved, Some(&saved), restore).unwrap(),
                !restore
            );
            assert_eq!(run_change_required(&saved, None, restore).unwrap(), restore);
        }
    }

    #[test]
    fn untrusted_legacy_and_unreadable_records_block_cleanup() {
        for (name, raw) in [
            (OEM_TAKEOVER_KEY, serde_json::to_string(&fixture()).unwrap()),
            (LEGACY_DISABLED_SERVICES_KEY, "OSDServer;Spooler".into()),
            (LEGACY_DISABLED_SERVICES_KEY, "OSDServer".into()),
        ] {
            let result = uninstall_after_restore(
                || check_legacy_records(|key| Ok((key == name).then(|| raw.clone()))),
                || panic!("legacy record must survive"),
            );
            assert!(result.unwrap_err().contains(name));
        }
        assert!(check_legacy_records(|_| Err("unreadable".into())).is_err());
        assert!(check_legacy_records(|_| Ok(None)).is_ok());
        assert!(decode_string(&[65, 0]).is_err());
        assert!(decode_string(&[65, 0, 0]).is_err());
        assert!(decode_string(&[65, 0, 0, 0, 66, 0, 0, 0]).is_err());
    }

    #[test]
    fn oem_takeover_requires_exact_persisted_snapshots() {
        let rec = fixture();
        let mut changed = rec.clone();
        changed.services[0].orig_start_type = SERVICE_DEMAND_START;
        changed.run_values[0].reg_type = REG_SZ.0;
        changed.tasks[0].arguments.clear();
        for (tasks, runs, services) in [
            (&changed.tasks, &rec.run_values, &rec.services),
            (&rec.tasks, &changed.run_values, &rec.services),
            (&rec.tasks, &rec.run_values, &changed.services),
        ] {
            assert!(
                persist_before_takeover(&rec, tasks, runs, services, |_| panic!(
                    "mismatched snapshot must not replace the original"
                ))
                .is_err()
            );
        }
        let result =
            persist_before_takeover(&rec, &rec.tasks, &rec.run_values, &rec.services, |saved| {
                assert_eq!(saved, &rec);
                Err("write denied".into())
            });
        assert_eq!(result.unwrap_err(), "write denied");
    }

    #[test]
    fn oem_restore_failure_preserves_record() {
        assert!(elevated_uninstall_result(EXIT_OEM_RESTORE_REQUIRED)
            .unwrap_err().contains("恢复记录已保留"));
        use std::cell::Cell;
        let original = fixture();
        let mut persisted = Some(original.clone());
        let cleaned = Cell::new(false);
        for retry in [false, true] {
            let loaded = persisted.clone().unwrap();
            let mut attempted = Vec::new();
            let result = uninstall_after_restore(
                || {
                    restore_record(
                        &loaded,
                        |tasks| {
                            assert_eq!(tasks, original.tasks.as_slice());
                            Vec::new()
                        },
                        |rv| {
                            assert_eq!(rv, &original.run_values[0]);
                            Ok(())
                        },
                        |svc| {
                            attempted.push(svc.name.clone());
                            if retry {
                                Ok(())
                            } else {
                                Err("injected SCM failure".into())
                            }
                        },
                        || {
                            persisted = None;
                            Ok(())
                        },
                    )
                },
                || {
                    cleaned.set(true);
                    Ok(())
                },
            );
            assert_eq!(attempted, ["OSDServer"]);
            assert_eq!(cleaned.get(), retry);
            if retry {
                result.unwrap();
                assert!(persisted.is_none());
            } else {
                let error = result.unwrap_err();
                assert!(error.contains("OSDServer") && error.contains("injected SCM failure"));
                assert_eq!(persisted.as_ref(), Some(&original));
            }
        }
    }

    #[test]
    fn oem_task_run_and_record_clear_failures_abort_uninstall() {
        let record = fixture();
        let err = uninstall_after_restore(
            || {
                restore_record(
                    &record,
                    |_| vec!["task failure".into()],
                    |_| Err("run failure".into()),
                    |_| Ok(()),
                    || panic!("partial restore must not clear the record"),
                )
            },
            || panic!("must not uninstall"),
        )
        .unwrap_err();
        assert!(err.contains("task failure") && err.contains("run failure"));
        let err = uninstall_after_restore(
            || {
                restore_record(
                    &record,
                    |_| Vec::new(),
                    |_| Ok(()),
                    |_| Ok(()),
                    || Err("clear failed".into()),
                )
            },
            || panic!("must not uninstall"),
        )
        .unwrap_err();
        assert!(err.contains("clear failed"));
    }

    #[test]
    fn merge_takeover_record_preserves_original_state() {
        let task = |path: &str| {
            let mut t = fixture().tasks.remove(0);
            t.path = path.into();
            t
        };
        let mut rec = OemTakeoverRecord {
            version: OEM_TAKEOVER_VERSION,
            user_sid: None,
            tasks: vec![task(r"\HONOR\TaskA")],
            run_values: vec![SavedRunValue {
                root: "HKLM".into(),
                subkey: r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run".into(),
                name: "RunA".into(),
                reg_type: 1,
                value: r"C:\Original\a.exe".into(),
            }],
            services: vec![SavedOemService {
                name: "OSDServer".into(),
                image_path: r"C:\Windows\system32\RPC\OSD\osdservice.exe".into(),
                orig_start_type: 2, // SERVICE_AUTO_START
                had_failure_actions: true,
                failure_actions_hex: Some("01020304".into()),
                failure_actions_flag: Some(1),
            }],
        };

        merge_takeover_record(
            &mut rec,
            vec![task(r"\honor\taska"), task(r"\HONOR\TaskB")],
            vec![
                SavedRunValue {
                    root: "hklm".into(),
                    subkey: r"software\microsoft\windows\currentversion\run".into(),
                    name: "runa".into(),
                    reg_type: 2,
                    value: r"C:\Overwritten\a.exe".into(),
                },
                SavedRunValue {
                    root: "HKCU".into(),
                    subkey: r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run".into(),
                    name: "RunB".into(),
                    reg_type: 1,
                    value: r"C:\Original\b.exe".into(),
                },
            ],
            vec![
                SavedOemService {
                    name: "osdserver".into(),
                    image_path: r"C:\Windows\system32\RPC\OSD\osdservice.exe".into(),
                    orig_start_type: 4, // Must NOT overwrite original 2
                    had_failure_actions: false,
                    failure_actions_hex: None,
                    failure_actions_flag: None,
                },
                SavedOemService {
                    name: "MBAMainService".into(),
                    image_path: r"C:\Windows\system32\RPC\OSD\osdserver.exe".into(),
                    orig_start_type: 3, // SERVICE_DEMAND_START
                    had_failure_actions: false,
                    failure_actions_hex: None,
                    failure_actions_flag: None,
                },
            ],
        );

        assert_eq!(rec.version, OEM_TAKEOVER_VERSION);
        assert_eq!(rec.tasks.len(), 2);
        assert_eq!(rec.run_values.len(), 2);
        assert_eq!(rec.run_values[0].value, r"C:\Original\a.exe");
        assert_eq!(rec.services.len(), 2);
        assert_eq!(rec.services[0].orig_start_type, 2);
        assert_eq!(rec.services[0].failure_actions_hex.as_deref(), Some("01020304"));
        assert_eq!(rec.services[0].failure_actions_flag, Some(1));
        assert_eq!(rec.services[1].name, "MBAMainService");
        assert_eq!(rec.services[1].orig_start_type, 3);
    }
}
