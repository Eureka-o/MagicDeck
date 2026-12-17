use crate::features::charge_limit;
use crate::maintenance::autostart;
use crate::native::registry;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\MagicDeck";
const MACHINE_REG_KEY: &str = r"SOFTWARE\MagicDeck";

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

fn kill_other_installed_instances() {
    let dir_lower = install_dir().to_string_lossy().to_ascii_lowercase();
    let my_pid = std::process::id();
    let pids: Vec<u32> = snapshot_processes()
        .into_iter()
        .filter(|(pid, name)| *pid != my_pid && name == "magicdeck.exe")
        .filter(|(pid, _)| process_image_path_lower(*pid).starts_with(&dir_lower))
        .map(|(pid, _)| pid)
        .collect();
    if !pids.is_empty() {
        let _ = terminate_pids_and_wait(&pids, 1000);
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
        crate::native::win32::signal_show_event("Local\\MagicDeckUiQuit");
        crate::native::win32::signal_show_event("Local\\MagicDeckQuit");
        for _ in 0..10 {
            std::thread::sleep(std::time::Duration::from_millis(150));
            if !is_installed_running() {
                break;
            }
        }
        if is_installed_running() {
            install_log("Graceful quit timed out, terminating installed MagicDeck.exe");
            kill_other_installed_instances();
            std::thread::sleep(std::time::Duration::from_millis(350));
        }
    }

    std::fs::create_dir_all(&dir).map_err(|e| format!("Failed to create Program Files dir: {e}"))?;
    if !src.to_string_lossy().eq_ignore_ascii_case(&dst.to_string_lossy()) {
        // On Windows, a just-killed .exe can stay locked for 1-3s by Defender/kernel section mapping,
        // but renaming it aside (MagicDeck.exe -> MagicDeck.exe.old) succeeds immediately and lets
        // us write the fresh MagicDeck.exe with zero sharing violations (os error 32).
        let old = dir.join("MagicDeck.exe.old");
        let _ = std::fs::remove_file(&old);
        if dst.exists() {
            if let Err(e) = std::fs::rename(&dst, &old) {
                install_log(&format!("Rename old exe skipped ({e}), will overwrite directly"));
            } else {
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
                        let _ = std::fs::rename(&dst, &old);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
        }
        if let Some(e) = last_err {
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
        let _ = crate::features::pc_manager_compat::set_mode("full");
        set_osd_server_enabled(false);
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

pub(crate) fn apply_oem_takeover(at_startup: bool) -> Result<(), String> {
    if !crate::native::win32::is_elevated() {
        return Err("需要管理员权限才能停用并接管官方 OSD 与管家服务。".to_string());
    }
    let _guard = crate::native::win32::SingleInstanceGuard::acquire(r"Local\MagicDeck.OemControl")
        .ok_or("正在更改官方服务，请稍后再试")?;
    if at_startup {
        if crate::features::pc_manager_compat::read_mode() != "full" {
            return Err("兼容模式已更改，取消自动接管".into());
        }
    } else {
        crate::features::pc_manager_compat::set_mode("full")?;
    }
    set_osd_server_enabled(false);
    let status = crate::features::pc_manager_compat::oem_status();
    if !status.observed || status.conflicts() || status.update_active() {
        return Err(status.summary().into());
    }
    Ok(())
}

pub fn restore_oem_osd() -> Result<(), String> {
    if !crate::native::win32::is_elevated() {
        return Err("需要管理员权限才能恢复官方 OSD 与管家服务。".to_string());
    }
    let _guard = crate::native::win32::SingleInstanceGuard::acquire(r"Local\MagicDeck.OemControl")
        .ok_or("正在更改官方服务，请稍后再试")?;
    crate::features::pc_manager_compat::set_mode("auto")?;
    set_osd_server_enabled(true);
    Ok(())
}

fn matches_oem_service_policy(name: &str, display_name: &str, path: &str) -> bool {
    let lower_name = name.to_ascii_lowercase();
    if matches!(
        lower_name.as_str(),
        "magicdeck" | "hns" | "guardservice"
    ) || lower_name.contains("hisuite")
    {
        return false;
    }
    const KNOWN: &[&str] = &[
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
    ];
    if KNOWN.iter().any(|k| k.eq_ignore_ascii_case(&lower_name)) {
        return true;
    }
    let name_prefixes = [
        "huawei", "honor", "hwosd", "mbamain", "matebook", "pcmanager", "osdserver",
        "osdservice", "hnbasic", "hnservice", "huntercamp", "hnrsm", "hnlcd", "hnupdate",
    ];
    if name_prefixes.iter().any(|p| lower_name.starts_with(p)) {
        return true;
    }
    let lower_disp = display_name.to_ascii_lowercase();
    let disp_prefixes = [
        "huawei", "honor", "matebook", "magicbook", "pc manager", "osd ",
    ];
    if disp_prefixes.iter().any(|p| lower_disp.starts_with(p)) {
        return true;
    }
    matches_oem_path_token(path)
}

fn matches_oem_path_token(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("magicdeck") || lower.contains("hisuite") || lower.contains("guardservice") {
        return false;
    }
    const PATH_TOKENS: &[&str] = &[
        r"\huawei\pcmanager",
        r"\honor\pcmanager",
        r"\huawei\osd",
        r"\honor\osd",
        r"\honor\honorpcmanager",
        r"\huawei\huaweipcmanager",
        r"\honor\common",
        r"\honor\basicservice",
        r"\honor\huntercamp",
        r"\honor\hnlcdenhancement",
        r"\honor\hnrsmservice",
        r"\honor\hnupdateservice",
        r"\honor\magicanimation",
        r"\honor\notifcontrolui",
        r"\rpc\osd\",
        "pcmanagermainservice.exe",
        "mbaprocesswatcher.exe",
        "hnupdateservice.exe",
        "hncheckupdateui.exe",
        "hnupdateclient.exe",
        "hnservicemonitor.exe",
        "huntercampservice.exe",
        "osd_daemon.exe",
        "osdservice.exe",
        "startosdserver.exe",
    ];
    PATH_TOKENS.iter().any(|tok| lower.contains(tok))
}

fn matches_oem_process(exe_name: &str, full_path: &str) -> bool {
    let lower_name = exe_name.trim().to_ascii_lowercase();
    if matches!(
        lower_name.as_str(),
        "magicdeck.exe" | "hsuper.exe" | "h-super.exe" | "guardservice.exe"
    ) {
        return false;
    }
    const KNOWN_PROCS: &[&str] = &[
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
    ];
    if KNOWN_PROCS.iter().any(|&p| p == lower_name) {
        return true;
    }
    !full_path.is_empty() && matches_oem_path_token(full_path)
}

fn matches_oem_task(task_path: &str, task_name: &str, action_cmd: &str) -> bool {
    let lower_name = task_name.to_ascii_lowercase();
    if lower_name.starts_with("magicdeck")
        || lower_name.starts_with("guardservice")
        || lower_name.contains("hisuite")
    {
        return false;
    }
    let lower_path = task_path.to_ascii_lowercase();
    const TASK_TOKENS: &[&str] = &[
        "pcmanager",
        "huntercamp",
        "hnupdate",
        "updateservice",
        "osdserver",
        "osdservice",
        "startosdserver",
    ];
    if TASK_TOKENS
        .iter()
        .any(|tok| lower_name.contains(tok) || lower_path.contains(tok))
        || lower_name.starts_with("osd")
        || lower_path.contains(r"\osd\")
        || lower_path.contains(r"\honor\osd")
        || lower_path.contains(r"\huawei\osd")
    {
        return true;
    }
    !action_cmd.is_empty() && matches_oem_path_token(action_cmd)
}

fn disable_oem_scheduled_tasks_com() -> Vec<String> {
    use windows::core::{Interface, BSTR, VARIANT};
    use windows::Win32::Foundation::VARIANT_BOOL;
    use windows::Win32::System::TaskScheduler::{IExecAction, ITaskFolder};

    fn walk_folder(folder: &ITaskFolder, disabled: &mut Vec<String>) {
        if let Ok(tasks) = unsafe { folder.GetTasks(1) } {
            let count = unsafe { tasks.Count() }.unwrap_or(0);
            for idx in 1..=count {
                let Ok(task) = (unsafe { tasks.get_Item(&VARIANT::from(idx)) }) else {
                    continue;
                };
                if unsafe { task.Enabled() }.ok().is_some_and(|b| !b.as_bool()) {
                    continue;
                }
                let name = unsafe { task.Name() }.map(|b| b.to_string()).unwrap_or_default();
                let path = unsafe { task.Path() }.map(|b| b.to_string()).unwrap_or_default();
                let mut action_cmd = String::new();
                if let Ok(def) = unsafe { task.Definition() } {
                    if let Ok(actions) = unsafe { def.Actions() } {
                        let mut acount = 0i32;
                        if unsafe { actions.Count(&mut acount) }.is_ok() {
                            for ai in 1..=acount {
                                if let Ok(act) = unsafe { actions.get_Item(ai) } {
                                    if let Ok(exec) = act.cast::<IExecAction>() {
                                        let mut p = BSTR::new();
                                        if unsafe { exec.Path(&mut p) }.is_ok() {
                                            action_cmd.push(' ');
                                            action_cmd.push_str(&p.to_string());
                                        }
                                        let mut a = BSTR::new();
                                        if unsafe { exec.Arguments(&mut a) }.is_ok() {
                                            action_cmd.push(' ');
                                            action_cmd.push_str(&a.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if matches_oem_task(&path, &name, &action_cmd) {
                    if unsafe { task.SetEnabled(VARIANT_BOOL::from(false)) }.is_ok() {
                        disabled.push(path);
                    }
                }
            }
        }
        if let Ok(subfolders) = unsafe { folder.GetFolders(0) } {
            let fcount = unsafe { subfolders.Count() }.unwrap_or(0);
            for idx in 1..=fcount {
                if let Ok(sub) = unsafe { subfolders.get_Item(&VARIANT::from(idx)) } {
                    walk_folder(&sub, disabled);
                }
            }
        }
    }

    let mut disabled = Vec::new();
    let _ = autostart::with_task_service(|service| {
        if let Ok(root) = unsafe { service.GetFolder(&BSTR::from(r"\")) } {
            walk_folder(&root, &mut disabled);
        }
        Ok(())
    });
    disabled
}

fn kill_oem_processes_native() -> Vec<String> {
    let mut target_pids = Vec::new();
    let mut names = Vec::new();
    for (pid, name) in snapshot_processes() {
        if pid <= 4 || pid == std::process::id() {
            continue;
        }
        let path = if name.contains("honor")
            || name.contains("huawei")
            || name.contains("hn")
            || name.contains("osd")
            || name.contains("mba")
            || name.contains("pcmanager")
            || name.contains("hunter")
        {
            process_image_path_lower(pid)
        } else {
            String::new()
        };
        if matches_oem_process(&name, &path) {
            target_pids.push(pid);
            names.push(format!("{name}({pid})"));
        }
    }
    if !target_pids.is_empty() {
        let _ = terminate_pids_and_wait(&target_pids, 1000);
    }
    names
}

fn clean_oem_run_keys_native() {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegEnumValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER,
        HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
    };

    const RUN_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
    const WOW_RUN_SUBKEY: &str = r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Run";

    for (root, subkey) in [
        (HKEY_LOCAL_MACHINE, RUN_SUBKEY),
        (HKEY_LOCAL_MACHINE, WOW_RUN_SUBKEY),
        (HKEY_CURRENT_USER, RUN_SUBKEY),
    ] {
        let wide_sub = to_wide_null(subkey);
        let mut hkey = HKEY::default();
        if unsafe {
            RegOpenKeyExW(
                root,
                PCWSTR(wide_sub.as_ptr()),
                0,
                KEY_READ | KEY_SET_VALUE,
                &mut hkey,
            )
        }
        .is_err()
        {
            continue;
        }
        let mut to_delete = Vec::new();
        let mut index = 0u32;
        loop {
            let mut name_buf = [0u16; 256];
            let mut name_len = name_buf.len() as u32;
            let mut ty = 0u32;
            let mut data = [0u8; 2048];
            let mut data_len = data.len() as u32;
            let res = unsafe {
                RegEnumValueW(
                    hkey,
                    index,
                    PWSTR(name_buf.as_mut_ptr()),
                    &mut name_len,
                    None,
                    Some(&mut ty),
                    Some(data.as_mut_ptr()),
                    Some(&mut data_len),
                )
            };
            if res.is_err() {
                break;
            }
            let reg_ty = REG_VALUE_TYPE(ty);
            if (reg_ty == REG_SZ || reg_ty == REG_EXPAND_SZ) && data_len >= 2 {
                let u16_slice = unsafe {
                    std::slice::from_raw_parts(data.as_ptr() as *const u16, (data_len as usize) / 2)
                };
                let end = u16_slice.iter().position(|&c| c == 0).unwrap_or(u16_slice.len());
                let val_str = String::from_utf16_lossy(&u16_slice[..end]);
                if matches_oem_path_token(&val_str) {
                    let vname = String::from_utf16_lossy(&name_buf[..name_len as usize]);
                    to_delete.push(vname);
                }
            }
            index += 1;
        }
        for vname in to_delete {
            let wname = to_wide_null(&vname);
            let _ = unsafe { RegDeleteValueW(hkey, PCWSTR(wname.as_ptr())) };
        }
        unsafe { let _ = RegCloseKey(hkey); }
    }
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
    if needed == 0 {
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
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
    Some((cfg.dwStartType, wider_to_string(cfg.lpBinaryPathName)))
}

fn disable_oem_services_native() -> (Vec<String>, Vec<String>, Vec<String>) {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Services::{
        ChangeServiceConfig2W, ChangeServiceConfigW, ControlService, EnumServicesStatusExW,
        OpenSCManagerW, OpenServiceW, QueryServiceStatus, ENUM_SERVICE_STATUS_PROCESSW,
        SC_ENUM_PROCESS_INFO, SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT,
        SC_MANAGER_ENUMERATE_SERVICE, SERVICE_ALL_ACCESS, SERVICE_CHANGE_CONFIG,
        SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, SERVICE_CONTROL_STOP,
        SERVICE_DISABLED, SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE, SERVICE_QUERY_CONFIG,
        SERVICE_QUERY_STATUS, SERVICE_STATE_ALL, SERVICE_STATUS, SERVICE_STOP, SERVICE_STOPPED,
        SERVICE_WIN32,
    };

    struct MatchedSvc {
        name: String,
        running_or_pending: bool,
        start_type: u32,
    }

    let mut scm_raw = unsafe {
        OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_ALL_ACCESS)
    };
    if scm_raw.is_null() {
        scm_raw = unsafe {
            OpenSCManagerW(
                std::ptr::null(),
                std::ptr::null(),
                SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE,
            )
        };
    }
    if scm_raw.is_null() {
        let err = unsafe { GetLastError() };
        install_log(&format!("OpenSCManagerW failed: err={err}"));
        return (Vec::new(), Vec::new(), Vec::new());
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
        return (Vec::new(), Vec::new(), Vec::new());
    }
    let mut buf = vec![0u8; bytes_needed as usize];
    resume_handle = 0;
    let ok = unsafe {
        EnumServicesStatusExW(
            scm_raw,
            SC_ENUM_PROCESS_INFO,
            SERVICE_WIN32,
            SERVICE_STATE_ALL,
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut bytes_needed,
            &mut services_returned,
            &mut resume_handle,
            std::ptr::null(),
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        install_log(&format!("EnumServicesStatusExW failed: err={err}"));
        return (Vec::new(), Vec::new(), Vec::new());
    }

    let entries = unsafe {
        std::slice::from_raw_parts(
            buf.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>(),
            services_returned as usize,
        )
    };

    let mut matched = Vec::new();
    for entry in entries {
        let name = wider_to_string(entry.lpServiceName);
        let disp = wider_to_string(entry.lpDisplayName);
        let pre_match = matches_oem_service_policy(&name, &disp, "");
        let wname = to_wide_null(&name);
        let desired = if pre_match {
            SERVICE_ALL_ACCESS
        } else {
            SERVICE_QUERY_CONFIG
        };
        let mut hsvc = unsafe { OpenServiceW(scm_raw, wname.as_ptr(), desired) };
        if hsvc.is_null() && pre_match {
            hsvc = unsafe {
                OpenServiceW(
                    scm_raw,
                    wname.as_ptr(),
                    SERVICE_QUERY_CONFIG | SERVICE_CHANGE_CONFIG | SERVICE_STOP | SERVICE_QUERY_STATUS,
                )
            };
        }
        if hsvc.is_null() {
            if pre_match {
                let err = unsafe { GetLastError() };
                install_log(&format!("OpenServiceW failed for {name}: err={err}"));
            }
            continue;
        }
        let _svc = ScHandleGuard(hsvc);
        let (start_type, bin_path) = query_service_config_info(hsvc).unwrap_or((u32::MAX, String::new()));
        if matches_oem_service_policy(&name, &disp, &bin_path) {
            matched.push(MatchedSvc {
                name,
                running_or_pending: entry.ServiceStatusProcess.dwCurrentState != SERVICE_STOPPED,
                start_type,
            });
        }
    }

    // 1) Request clean stop on any running OEM service first, then force-kill OEM processes
    // (including HnServiceMonitor.exe / HnUpdateService.exe) BEFORE setting Start=4.
    for svc in &matched {
        if !svc.running_or_pending {
            continue;
        }
        let wname = to_wide_null(&svc.name);
        let hsvc = unsafe { OpenServiceW(scm_raw, wname.as_ptr(), SERVICE_STOP | SERVICE_QUERY_STATUS) };
        if !hsvc.is_null() {
            let _g = ScHandleGuard(hsvc);
            let mut st = unsafe { std::mem::zeroed::<SERVICE_STATUS>() };
            unsafe {
                ControlService(hsvc, SERVICE_CONTROL_STOP, &mut st);
            }
        }
    }
    let mut killed = kill_oem_processes_native();
    if matched.iter().any(|m| m.running_or_pending) {
        std::thread::sleep(std::time::Duration::from_millis(120));
        killed.extend(kill_oem_processes_native());
    }
    killed.sort();
    killed.dedup();

    // 2) Re-verify stopped, apply SERVICE_DISABLED + clear failure actions via SCM and HKLM,
    // and verify the final post-state instead of assuming success.
    let mut disabled = Vec::new();
    let mut diagnostics = Vec::new();
    for svc in &matched {
        let wname = to_wide_null(&svc.name);
        let mut hsvc = unsafe { OpenServiceW(scm_raw, wname.as_ptr(), SERVICE_ALL_ACCESS) };
        if hsvc.is_null() {
            hsvc = unsafe {
                OpenServiceW(
                    scm_raw,
                    wname.as_ptr(),
                    SERVICE_QUERY_CONFIG | SERVICE_CHANGE_CONFIG | SERVICE_STOP | SERVICE_QUERY_STATUS,
                )
            };
        }
        if hsvc.is_null() {
            let err = unsafe { GetLastError() };
            diagnostics.push(format!("{}: OpenServiceW err={err}", svc.name));
            continue;
        }
        let _g = ScHandleGuard(hsvc);

        let mut st = unsafe { std::mem::zeroed::<SERVICE_STATUS>() };
        if unsafe { QueryServiceStatus(hsvc, &mut st) } != 0 && st.dwCurrentState != SERVICE_STOPPED
        {
            unsafe {
                ControlService(hsvc, SERVICE_CONTROL_STOP, &mut st);
            }
        }

        let reg_subkey = format!(r"SYSTEM\CurrentControlSet\Services\{}", svc.name);
        let had_failure_actions = registry::has_hklm_value(&reg_subkey, "FailureActions");
        let had_failure_flag =
            registry::has_hklm_value(&reg_subkey, "FailureActionsOnNonCrashFailures");
        let had_failure_props = had_failure_actions || had_failure_flag;

        let mut scm_err = None;
        if svc.start_type != SERVICE_DISABLED || svc.running_or_pending {
            let ok = unsafe {
                ChangeServiceConfigW(
                    hsvc,
                    SERVICE_NO_CHANGE,
                    SERVICE_DISABLED,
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
                scm_err = Some(unsafe { GetLastError() });
            }
        }

        if had_failure_props || svc.start_type != SERVICE_DISABLED {
            let mut fa = SERVICE_FAILURE_ACTIONSW {
                dwResetPeriod: 0,
                lpRebootMsg: std::ptr::null_mut(),
                lpCommand: std::ptr::null_mut(),
                cActions: 0,
                lpsaActions: std::ptr::null_mut(),
            };
            unsafe {
                ChangeServiceConfig2W(
                    hsvc,
                    SERVICE_CONFIG_FAILURE_ACTIONS,
                    (&raw mut fa).cast(),
                );
            }
            let mut flag_zero: u32 = 0;
            unsafe {
                ChangeServiceConfig2W(
                    hsvc,
                    SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
                    (&raw mut flag_zero).cast(),
                );
            }
        }

        let mut reg_err = None;
        if registry::read_hklm_dword(&reg_subkey, "Start") != Some(4) {
            if let Err(e) = registry::write_hklm_dword(&reg_subkey, "Start", 4) {
                reg_err = Some(e);
            }
        }
        if had_failure_actions {
            let _ = registry::delete_hklm_value(&reg_subkey, "FailureActions");
        }
        if had_failure_flag {
            let _ = registry::delete_hklm_value(&reg_subkey, "FailureActionsOnNonCrashFailures");
        }

        let post_scm = query_service_config_info(hsvc).map(|(s, _)| s);
        let post_reg = registry::read_hklm_dword(&reg_subkey, "Start");
        if post_scm == Some(SERVICE_DISABLED) && post_reg == Some(4) {
            disabled.push(svc.name.clone());
        } else {
            diagnostics.push(format!(
                "{}: post_scm={post_scm:?}, post_reg={post_reg:?}, scm_err={scm_err:?}, reg_err={reg_err:?}",
                svc.name
            ));
        }
    }

    (disabled, killed, diagnostics)
}

fn set_osd_server_enabled(enabled: bool) {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Services::{
        ChangeServiceConfigW, OpenSCManagerW, OpenServiceW, StartServiceW, SC_MANAGER_ALL_ACCESS,
        SERVICE_AUTO_START, SERVICE_CHANGE_CONFIG, SERVICE_NO_CHANGE, SERVICE_START,
    };

    if enabled {
        let saved = registry::read_hkcu_string(registry::H_SUPER_KEY, "Setup.DisabledOemServices")
            .unwrap_or_else(|| {
                "OSDServer;MBAMainService;HunterCampService;Huawei OSDMainService;OSDService"
                    .to_string()
            });
        let scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_ALL_ACCESS) };
        if !scm.is_null() {
            let _scm = ScHandleGuard(scm);
            for svc in saved.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                let wname = to_wide_null(svc);
                let hsvc = unsafe {
                    OpenServiceW(scm, wname.as_ptr(), SERVICE_CHANGE_CONFIG | SERVICE_START)
                };
                if hsvc.is_null() {
                    let err = unsafe { GetLastError() };
                    install_log(&format!("Restore OpenServiceW failed for {svc}: err={err}"));
                    continue;
                }
                let _g = ScHandleGuard(hsvc);
                unsafe {
                    ChangeServiceConfigW(
                        hsvc,
                        SERVICE_NO_CHANGE,
                        SERVICE_AUTO_START,
                        SERVICE_NO_CHANGE,
                        std::ptr::null(),
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        std::ptr::null(),
                        std::ptr::null(),
                        std::ptr::null(),
                        std::ptr::null(),
                    );
                    StartServiceW(hsvc, 0, std::ptr::null());
                }
            }
        }
        let _ =
            registry::write_hkcu_string(registry::H_SUPER_KEY, "Setup.DisabledOemServices", None);
        install_log("Restored OEM OSD & PC Manager services");
        return;
    }

    let tasks = disable_oem_scheduled_tasks_com();
    let (disabled, killed, diagnostics) = disable_oem_services_native();
    clean_oem_run_keys_native();
    let extra_killed = kill_oem_processes_native();

    if !disabled.is_empty() {
        let svcs = disabled.join(";");
        let _ = registry::write_hkcu_string(
            registry::H_SUPER_KEY,
            "Setup.DisabledOemServices",
            Some(&svcs),
        );
        install_log(&format!("Disabled OEM services: {svcs}"));
    }
    if !diagnostics.is_empty() {
        install_log(&format!(
            "OEM service disable incomplete (external lock or policy): {}",
            diagnostics.join(" | ")
        ));
    }
    if !tasks.is_empty() {
        install_log(&format!("Disabled OEM tasks: {}", tasks.join(";")));
    }
    let mut all_killed = killed;
    all_killed.extend(extra_killed);
    all_killed.sort();
    all_killed.dedup();
    if !all_killed.is_empty() {
        install_log(&format!("Killed OEM processes: {}", all_killed.join(";")));
    }
    install_log("Finished OEM takeover attempt");
}

fn is_installed_running() -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::CloseHandle;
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

pub fn uninstall_local(keep_settings: bool, reset_charge_limit: bool) -> Result<(), String> {
    crate::native::win32::signal_show_event("Local\\MagicDeckQuit");
    if reset_charge_limit {
        let _ = charge_limit::apply_preset("Off");
    }
    let _ = autostart::set_enabled(false);
    set_osd_server_enabled(true);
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
    let esc = |p: &PathBuf| p.to_string_lossy().replace('\'', "''");
    let dir_ps = esc(&dir);
    let local_ps = esc(&local_dir);
    let temp_ps = esc(&temp_drivers);

    let mut script = format!(
        "$dir='{dir_ps}';$local='{local_ps}';$tmp='{temp_ps}';\
         for($i=0;$i -lt 120;$i++){{\
           $p=Get-Process -Name 'MagicDeck' -ErrorAction SilentlyContinue | Where-Object {{ $_.Path -and $_.Path.StartsWith($dir,[StringComparison]::OrdinalIgnoreCase) }};\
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
    let lnk = shortcut_path().to_string_lossy().to_string();
    let target = exe.to_string_lossy().to_string();
    let ps = format!(
        "$s=(New-Object -ComObject WScript.Shell).CreateShortcut('{lnk}');$s.TargetPath='{target}';$s.Save()"
    );
    let _ = std::process::Command::new("powershell")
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

    #[test]
    fn oem_service_policy_protects_magicdeck_and_system_critical_services() {
        assert!(!matches_oem_service_policy("MagicDeck", "MagicDeck", r"C:\Program Files\MagicDeck\MagicDeck.exe"));
        assert!(!matches_oem_service_policy("hns", "Host Network Service", r"C:\Windows\System32\svchost.exe"));
        assert!(!matches_oem_service_policy("GuardService", "HONOR Guard Service", ""));
        assert!(!matches_oem_service_policy("HiSuiteService", "Huawei HiSuite", r"C:\Program Files\HiSuite\HiSuite.exe"));
        assert!(!matches_oem_service_policy("Spooler", "Print Spooler", r"C:\Windows\System32\spoolsv.exe"));
    }

    #[test]
    fn oem_service_policy_catches_safe_honor_and_huawei_pc_manager_services() {
        for svc in [
            "OSDServer",
            "osdservice",
            "MBAMainService",
            "HwPCCoreService",
            "HunterCampService",
            "HonorPCManagerService",
            "HnRSMService",
            "HnUpdateService",
        ] {
            assert!(
                matches_oem_service_policy(svc, svc, ""),
                "Expected safe OEM service {svc} to be matched"
            );
        }
        assert!(matches_oem_service_policy(
            "CustomSvc",
            "Custom",
            r"C:\Windows\system32\RPC\OSD\osdservice.exe"
        ));
        assert!(matches_oem_service_policy(
            "CustomSvc",
            "Custom",
            r"C:\Program Files\HONOR\BasicService\PCManagerMainService.exe"
        ));
        assert!(matches_oem_service_policy(
            "CustomSvc",
            "Custom",
            r"C:\Program Files\Huawei\PCManager\helper.exe"
        ));
    }

    #[test]
    fn oem_process_and_task_policies_protect_magicdeck_and_catch_oem() {
        assert!(!matches_oem_process("MagicDeck.exe", r"C:\Program Files\MagicDeck\MagicDeck.exe"));
        assert!(!matches_oem_process("GuardService.exe", r"C:\Program Files\HONOR\GuardService\GuardService.exe"));
        assert!(matches_oem_process("HnUpdateService.exe", r"C:\Program Files\HONOR\HnUpdateService\HnUpdateService.exe"));
        assert!(matches_oem_process("HnServiceMonitor.exe", ""));
        assert!(matches_oem_process("osdservice.exe", ""));
        assert!(matches_oem_process("helper.exe", r"C:\Program Files\HONOR\PCManager\helper.exe"));

        assert!(!matches_oem_task(r"\", "MagicDeck", r"C:\Program Files\MagicDeck\MagicDeck.exe"));
        assert!(matches_oem_task(r"\HONOR", "HnUpdateCheck", ""));
        assert!(matches_oem_task(r"\", "CustomTask", r"C:\Program Files\HONOR\HnUpdateService\HnUpdateClient.exe"));
    }

    #[test]
    fn install_paths_use_magicdeck_naming() {
        assert!(installed_exe().ends_with("MagicDeck.exe"));
        assert!(shortcut_path().ends_with("MagicDeck.lnk"));
    }
}
