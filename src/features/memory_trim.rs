//! Explicit, user-initiated trimming only. Unknown process identities are skipped.
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::sys_util::{last_error, wide, Handle};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MemoryTrimReport {
    pub tier: u8,
    pub before_avail_mib: f64,
    pub after_avail_mib: f64,
    #[serde(default)]
    pub after_total_mib: Option<f64>,
    pub reclaimed_mib: f64,
    pub trimmed_processes: u32,
    pub skipped_processes: u32,
    pub elapsed_ms: u64,
    pub note: String,
}

pub fn effective_trim_tier(tier: u8, privileged: bool) -> u8 {
    match tier {
        1 => 1,
        2 | 3 => {
            if privileged {
                tier
            } else {
                1
            }
        }
        _ => {
            if privileged {
                2
            } else {
                1
            }
        }
    }
}

pub fn tier_name(tier: u8) -> &'static str {
    match tier {
        1 => "轻量清理",
        3 => "深度清理",
        _ => "标准清理",
    }
}

pub fn saved_tier() -> u8 {
    registry::read_hkcu_dword(H_SUPER_KEY, "Memory.TrimTier")
        .and_then(|v| u8::try_from(v).ok())
        .filter(|t| (1..=3).contains(t))
        .unwrap_or(2)
}

pub fn set_saved_tier(tier: u8) -> Result<u8, String> {
    if !(1..=3).contains(&tier) {
        return Err("无效的内存清理档位（需 1..=3）".into());
    }
    registry::write_hkcu_dword(H_SUPER_KEY, "Memory.TrimTier", Some(u32::from(tier)))?;
    Ok(tier)
}

fn format_memory_mib(mib: f64) -> String {
    let bytes = mib * 1024.0 * 1024.0;
    let (value, unit) = if mib >= 1024.0 {
        (mib / 1024.0, "GB")
    } else if mib >= 1.0 {
        (mib, "MB")
    } else if bytes >= 1024.0 {
        (bytes / 1024.0, "KB")
    } else {
        (bytes, "B")
    };
    if value > 0.0 && value < 0.005 {
        return format!("<0.01 {unit}");
    }
    let number = format!("{value:.2}");
    let number = number.trim_end_matches('0').trim_end_matches('.');
    format!("{number} {unit}")
}

pub fn trim_result_title(report: &MemoryTrimReport) -> &'static str {
    if report.note == "Completed" {
        "内存清理完成"
    } else if report.note.starts_with("部分完成") {
        "内存清理部分完成"
    } else {
        "内存清理失败"
    }
}

pub fn format_trim_osd_subtitle(report: &MemoryTrimReport) -> String {
    const UNKNOWN: &str = "清理量和已用内存未知";
    let Some(total) = report.after_total_mib else {
        return UNKNOWN.into();
    };
    if !report.after_avail_mib.is_finite()
        || report.after_avail_mib < 0.0
        || !report.reclaimed_mib.is_finite()
        || report.reclaimed_mib < 0.0
    {
        return UNKNOWN.into();
    }
    let reclaimed = format_memory_mib(report.reclaimed_mib);
    if !total.is_finite() || total <= 0.0 || report.after_avail_mib > total {
        return format!("已清理 {reclaimed} · 已用内存未知");
    }
    let used = total - report.after_avail_mib;
    let percent = used / total * 100.0;
    let usage = if percent > 0.0 && percent <= 0.5 {
        "<1%".to_owned()
    } else if percent >= 99.5 && percent < 100.0 {
        ">99%".to_owned()
    } else {
        format!("{percent:.0}%")
    };
    format!("已清理 {reclaimed} · 已用 {}（{usage}）", format_memory_mib(used))
}

/// Posts a style-consistent memory cleanup OSD notification across all UI and hotkey triggers.
pub fn post_trim_osd(report: &MemoryTrimReport) {
    use crate::ui::osd_window::PopupIcon;
    let (icon, sub) = if report.after_total_mib.is_none()
        && !report.note.starts_with("部分完成")
        && !report.note.is_empty()
        && report.note != "Completed"
    {
        (PopupIcon::Warning, report.note.chars().take(44).collect())
    } else {
        (PopupIcon::MemoryTrim, format_trim_osd_subtitle(report))
    };
    crate::ui::osd_window::post_popup_sized(
        icon,
        trim_result_title(report),
        Some(sub),
        None,
        Some(300.0),
    );
}
use std::{
    mem::{size_of, zeroed},
    path::Path,
    ptr::null_mut,
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::*,
    Security::*,
    System::{
        LibraryLoader::{GetModuleHandleW, GetProcAddress},
        ProcessStatus::{EmptyWorkingSet, EnumProcesses, K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::*,
    },
    UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
};
#[link(name = "kernel32")]
extern "system" {
    fn ProcessIdToSessionId(dw_process_id: u32, p_session_id: *mut u32) -> i32;
}
fn available() -> Result<(f64, f64), String> {
    unsafe {
        let mut m: MEMORYSTATUSEX = zeroed();
        m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut m) == 0 {
            Err(last_error())
        } else {
            Ok((
                m.ullAvailPhys as f64 / 1048576.,
                m.ullTotalPhys as f64 / 1048576.,
            ))
        }
    }
}
fn excluded(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    stem.starts_with("game")
        || stem.starts_with("magicdeck")
        || matches!(
            stem,
            "system"
                | "registry"
                | "smss"
                | "csrss"
                | "wininit"
                | "services"
                | "lsass"
                | "svchost"
                | "dwm"
                | "audiodg"
                | "fontdrvhost"
                | "explorer"
                | "securityhealthservice"
                | "msmpeng"
                | "searchindexer"
                | "pcmanager"
                | "hnperformancecenter"
                | "hnpower"
                | "hnperfpwrnexus"
                | "huntercampservice"
                | "osd_daemon"
                | "osdservice"
                | "mbamainservice"
                | "nvcontainer"
                | "vgc"
                | "easyanticheat"
                | "battleye"
                | "winlogon"
                | "sihost"
                | "taskhostw"
        )
}
fn token(process: HANDLE, rights: u32) -> Result<Handle, String> {
    let mut h = null_mut();
    if unsafe { OpenProcessToken(process, rights, &mut h) } == 0 {
        return Err(last_error());
    }
    Ok(Handle(h))
}
fn owner(process: HANDLE) -> Result<Vec<usize>, String> {
    let t = token(process, TOKEN_QUERY)?;
    let mut buf = vec![0usize; 64];
    let mut len = 0;
    if unsafe {
        GetTokenInformation(
            t.0,
            TokenUser,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(buf.as_slice()) as u32,
            &mut len,
        )
    } == 0
        || (len as usize) < size_of::<TOKEN_USER>()
    {
        return Err(last_error());
    }
    Ok(buf)
}
const MIN_TRIM_WS_BYTES: usize = 24 * 1024 * 1024;

fn process_working_set_bytes(process: HANDLE) -> Option<usize> {
    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS = zeroed();
        pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if K32GetProcessMemoryInfo(process, &mut pmc, pmc.cb) != 0 {
            Some(pmc.WorkingSetSize)
        } else {
            None
        }
    }
}

/// Conservative threshold: skip processes below 24 MiB or with unreadable working set.
fn should_trim_working_set(ws_bytes: Option<usize>) -> bool {
    ws_bytes.is_some_and(|ws| ws >= MIN_TRIM_WS_BYTES)
}

fn should_skip_pid(
    pid: u32,
    current_pid: u32,
    foreground_pid: u32,
    extra_excluded_pids: &[u32],
) -> bool {
    matches!(pid, 0 | 4)
        || pid == current_pid
        || (foreground_pid != 0 && pid == foreground_pid)
        || extra_excluded_pids.contains(&pid)
}

fn same_directory(left: &Path, right: &Path) -> bool {
    left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
}

fn excluded_app_path(path: &Path, app_dir: &Path) -> bool {
    path.parent()
        .is_some_and(|dir| same_directory(dir, app_dir) || same_directory(dir, &app_dir.join("ui")))
}

enum CandidateResult {
    Skipped,
    Trimmed,
    Failed(String),
}

fn trim_candidate(
    pid: u32,
    current_pid: u32,
    session: u32,
    own: &[usize],
    foreground: u32,
    extra_excluded_pids: &[u32],
    app_dir: &Path,
) -> CandidateResult {
    unsafe {
        if should_skip_pid(pid, current_pid, foreground, extra_excluded_pids) {
            return CandidateResult::Skipped;
        }
        let mut id = 0;
        if ProcessIdToSessionId(pid, &mut id) == 0 || id != session {
            return CandidateResult::Skipped;
        }
        let raw = OpenProcess(
            PROCESS_SET_QUOTA | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        );
        if raw.is_null() {
            return CandidateResult::Skipped;
        }
        let h = Handle(raw);
        let Ok(user) = owner(h.0) else {
            return CandidateResult::Skipped;
        };
        if EqualSid(
            (*own.as_ptr().cast::<TOKEN_USER>()).User.Sid,
            (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid,
        ) == 0
        {
            return CandidateResult::Skipped;
        }
        let mut path = [0u16; 1024];
        let mut n = path.len() as u32;
        if QueryFullProcessImageNameW(h.0, 0, path.as_mut_ptr(), &mut n) == 0 {
            return CandidateResult::Skipped;
        }
        let Ok(path) = String::from_utf16(&path[..n as usize]) else {
            return CandidateResult::Skipped;
        };
        let Some(name) = path.rsplit('\\').next() else {
            return CandidateResult::Skipped;
        };
        if excluded(name) || excluded_app_path(Path::new(&path), app_dir) {
            return CandidateResult::Skipped;
        }
        if !should_trim_working_set(process_working_set_bytes(h.0)) {
            return CandidateResult::Skipped;
        }
        if EmptyWorkingSet(h.0) != 0 {
            CandidateResult::Trimmed
        } else {
            CandidateResult::Failed(format!("process {pid}: {}", last_error()))
        }
    }
}

#[derive(Default)]
struct Operations {
    successes: u32,
    errors: Vec<String>,
}

impl Operations {
    fn record(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => self.successes += 1,
            Err(error) => self.errors.push(error),
        }
    }

    fn finish(self) -> Result<String, String> {
        // Bound error details in a 16 KiB IPC frame even when hundreds of processes fail.
        let detail = || {
            let mut detail = self
                .errors
                .iter()
                .take(4)
                .cloned()
                .collect::<Vec<_>>()
                .join("；");
            if self.errors.len() > 4 {
                detail.push_str(&format!("（共 {} 项未完成）", self.errors.len()));
            }
            detail.chars().take(1024).collect::<String>()
        };
        if self.successes == 0 {
            if self.errors.is_empty() {
                Err("没有可整理的进程".into())
            } else {
                Err(detail())
            }
        } else if self.errors.is_empty() {
            Ok("Completed".into())
        } else {
            Ok(format!("部分完成：{}", detail()))
        }
    }
}

fn standard(
    report: &mut MemoryTrimReport,
    extra_excluded_pids: &[u32],
    operations: &mut Operations,
) -> Result<(), String> {
    let current_pid = unsafe { GetCurrentProcessId() };
    let exe = std::env::current_exe().map_err(|e| format!("current executable: {e}"))?;
    let exe_dir = exe.parent().ok_or("current executable has no directory")?;
    let app_dir = if exe_dir
        .file_name()
        .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("ui"))
    {
        exe_dir.parent().unwrap_or(exe_dir)
    } else {
        exe_dir
    };
    let mut session = 0;
    if unsafe { ProcessIdToSessionId(current_pid, &mut session) } == 0 {
        return Err(last_error());
    }
    let own = owner(unsafe { GetCurrentProcess() })?;
    let mut foreground = 0;
    unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), &mut foreground);
    }
    let mut ids = vec![0u32; 1024];
    loop {
        let cap = (ids.len() * 4) as u32;
        let mut n = 0;
        if unsafe { EnumProcesses(ids.as_mut_ptr(), cap, &mut n) } == 0 {
            return Err(last_error());
        }
        if n < cap {
            ids.truncate(n as usize / 4);
            break;
        }
        ids.resize(ids.len() * 2, 0)
    }
    for pid in ids {
        match trim_candidate(
            pid,
            current_pid,
            session,
            &own,
            foreground,
            extra_excluded_pids,
            app_dir,
        ) {
            CandidateResult::Trimmed => {
                report.trimmed_processes += 1;
                operations.record(Ok(()));
            }
            CandidateResult::Skipped => report.skipped_processes += 1,
            CandidateResult::Failed(error) => {
                report.skipped_processes += 1;
                operations.record(Err(error));
            }
        }
    }
    Ok(())
}
struct Privilege(Handle, TOKEN_PRIVILEGES);
impl Drop for Privilege {
    fn drop(&mut self) {
        if self.1.PrivilegeCount != 0 {
            unsafe {
                AdjustTokenPrivileges(self.0 .0, 0, &self.1, 0, null_mut(), null_mut());
            }
        }
    }
}
fn privilege_adjustment_failed(adjusted: i32, error: u32) -> bool {
    adjusted == 0 || error == ERROR_NOT_ALL_ASSIGNED
}

fn enable_privilege(name: &str) -> Result<Privilege, String> {
    unsafe {
        let t = token(GetCurrentProcess(), TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES)?;
        let mut p: TOKEN_PRIVILEGES = zeroed();
        p.PrivilegeCount = 1;
        p.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
        if LookupPrivilegeValueW(
            std::ptr::null(),
            wide(name).as_ptr(),
            &mut p.Privileges[0].Luid,
        ) == 0
        {
            return Err(last_error());
        }
        let mut old = zeroed();
        let mut n = 0;
        SetLastError(ERROR_SUCCESS);
        let adjusted = AdjustTokenPrivileges(
            t.0,
            0,
            &p,
            size_of::<TOKEN_PRIVILEGES>() as u32,
            &mut old,
            &mut n,
        );
        let error = GetLastError();
        if privilege_adjustment_failed(adjusted, error) {
            return Err(format!(
                "ElevationRequired: {}",
                std::io::Error::from_raw_os_error(error as i32)
            ));
        }
        Ok(Privilege(t, old))
    }
}
fn nt_memory_list_command(cmd: u32) -> Result<(), String> {
    unsafe {
        let module = GetModuleHandleW(wide("ntdll.dll").as_ptr());
        if module.is_null() {
            return Err(last_error());
        }
        let symbol = GetProcAddress(module, c"NtSetSystemInformation".as_ptr().cast())
            .ok_or("NtSetSystemInformation unavailable")?;
        type SetSystemInfo = unsafe extern "system" fn(u32, *const u32, u32) -> i32;
        let set: SetSystemInfo = std::mem::transmute(symbol);
        let status = set(80, &cmd, size_of::<u32>() as u32);
        if status < 0 {
            return Err(format!(
                "NtSetSystemInformation(80, {cmd}) failed: {status:#x}"
            ));
        }
        Ok(())
    }
}
fn resolve_effective_tier(tier: u8, privileged: bool) -> u8 {
    // Do not silently normalize invalid wire inputs.
    if tier == 0 {
        effective_trim_tier(tier, privileged)
    } else {
        tier
    }
}
/// Global memory-list commands (tier 2/3) purge Standby lists system-wide and cannot enforce
/// per-process exclusions; global Empty Working Sets (cmd=2) is intentionally omitted so
/// foreground/excluded processes keep their resident working sets intact.
fn commands_for_tier(tier: u8) -> &'static [u32] {
    match tier {
        2 => &[5],
        3 => &[5, 4],
        _ => &[],
    }
}

fn validate_tier(tier: u8, privileged: bool) -> Result<(), String> {
    match tier {
        1 => Ok(()),
        2 | 3 if privileged => Ok(()),
        2 | 3 => Err("ElevationRequired: system memory purge requires elevation".into()),
        _ => Err("Invalid tier".into()),
    }
}

fn perform(
    report: &mut MemoryTrimReport,
    privileged: bool,
    extra_excluded_pids: &[u32],
) -> Result<String, String> {
    validate_tier(report.tier, privileged)?;
    let mut operations = Operations::default();
    let _profile_guard = if report.tier >= 2 {
        Some(enable_privilege("SeProfileSingleProcessPrivilege")?)
    } else {
        None
    };
    let _quota_guard = if report.tier >= 2 {
        match enable_privilege("SeIncreaseQuotaPrivilege") {
            Ok(guard) => Some(guard),
            Err(error) => {
                operations.errors.push(format!("quota privilege: {error}"));
                None
            }
        }
    } else {
        None
    };
    if let Err(error) = standard(report, extra_excluded_pids, &mut operations) {
        operations.errors.push(format!("standard: {error}"));
    }
    for &cmd in commands_for_tier(report.tier) {
        operations.record(nt_memory_list_command(cmd));
    }
    operations.finish()
}

fn run_optimization(
    report: &mut MemoryTrimReport,
    privileged: bool,
    extra_excluded_pids: &[u32],
) -> Result<(), String> {
    validate_tier(report.tier, privileged)?;
    // The main window and the tray can be separate processes.
    let _guard = crate::native::win32::SingleInstanceGuard::acquire(r"Local\MagicDeck.MemoryTrim")
        .ok_or_else(|| "无法独占内存清理任务，请稍后再试".to_owned())?;
    let (before, _) = available()?;
    report.before_avail_mib = before;
    report.note = perform(report, privileged, extra_excluded_pids)?;
    match available() {
        Ok((after, total)) => {
            report.after_avail_mib = after;
            report.after_total_mib = Some(total);
            report.reclaimed_mib = (after - before).max(0.)
        }
        Err(e) => {
            if report.note == "Completed" {
                report.note = "部分完成".into();
            }
            report
                .note
                .push_str(&format!("（整理后读取可用内存失败：{e}）"));
        }
    }
    Ok(())
}

pub fn try_optimize_memory_with_exclusions(
    tier: u8,
    privileged: bool,
    extra_excluded_pids: &[u32],
) -> Result<MemoryTrimReport, String> {
    let start = Instant::now();
    let mut report = MemoryTrimReport {
        tier: resolve_effective_tier(tier, privileged),
        ..Default::default()
    };
    run_optimization(&mut report, privileged, extra_excluded_pids)?;
    report.elapsed_ms = start.elapsed().as_millis() as u64;
    Ok(report)
}

pub fn optimize_memory_with_exclusions(
    tier: u8,
    privileged: bool,
    extra_excluded_pids: &[u32],
) -> MemoryTrimReport {
    let start = Instant::now();
    let mut report = MemoryTrimReport {
        tier: resolve_effective_tier(tier, privileged),
        ..Default::default()
    };
    if let Err(error) = run_optimization(&mut report, privileged, extra_excluded_pids) {
        report.note = error;
    }
    report.elapsed_ms = start.elapsed().as_millis() as u64;
    report
}
pub fn optimize_memory(tier: u8, privileged: bool) -> MemoryTrimReport {
    optimize_memory_with_exclusions(tier, privileged, &[])
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protects_processes() {
        for name in [
            "GaMeBar.exe",
            "EXPLORER.EXE",
            "MagicDeck.UI.exe",
            "lsass",
            "OSD_Daemon.exe",
            "vgc",
        ] {
            assert!(excluded(name))
        }
        assert!(!excluded("editor.exe"));
    }
    #[test]
    fn deep_requires_elevation() {
        assert!(validate_tier(3, false)
            .unwrap_err()
            .starts_with("ElevationRequired"));
        assert!(validate_tier(2, false)
            .unwrap_err()
            .starts_with("ElevationRequired"));
        assert!(validate_tier(3, true).is_ok());
        assert!(validate_tier(4, true).is_err());
    }

    #[test]
    fn tier_zero_resolves_and_protects_extra_pids() {
        assert_eq!(resolve_effective_tier(0, true), 2);
        assert_eq!(resolve_effective_tier(0, false), 1);
        assert_eq!(resolve_effective_tier(3, true), 3);

        let busy_gpu_pids = [4200u32, 8888u32];
        assert!(should_skip_pid(0, 100, 200, &busy_gpu_pids));
        assert!(should_skip_pid(4, 100, 200, &busy_gpu_pids));
        assert!(should_skip_pid(100, 100, 200, &busy_gpu_pids));
        assert!(should_skip_pid(200, 100, 200, &busy_gpu_pids));
        assert!(should_skip_pid(4200, 100, 200, &busy_gpu_pids));
        assert!(!should_skip_pid(9999, 100, 200, &busy_gpu_pids));
    }

    #[test]
    fn protects_application_directories() {
        let root = Path::new(r"C:\Apps\MagicDeck");
        assert!(excluded_app_path(
            Path::new(r"C:\Apps\MagicDeck\helper.exe"),
            root
        ));
        assert!(excluded_app_path(
            Path::new(r"c:\apps\magicdeck\UI\child.exe"),
            root
        ));
        assert!(!excluded_app_path(
            Path::new(r"C:\Apps\MagicDeck\ui\other\child.exe"),
            root
        ));
        assert!(!excluded_app_path(
            Path::new(r"C:\Apps\MagicDeck2\child.exe"),
            root
        ));
    }

    #[test]
    fn deep_commands_never_flush_modified_pages() {
        assert!(commands_for_tier(1).is_empty());
        assert_eq!(commands_for_tier(2), &[5]);
        assert_eq!(commands_for_tier(3), &[5, 4]);
    }

    #[test]
    fn working_set_threshold_skips_small_and_unknown_processes() {
        assert!(!should_trim_working_set(None));
        assert!(!should_trim_working_set(Some(MIN_TRIM_WS_BYTES - 1)));
        assert!(should_trim_working_set(Some(MIN_TRIM_WS_BYTES)));
        assert!(should_trim_working_set(Some(128 * 1024 * 1024)));
    }

    #[test]
    fn privilege_adjustment_checks_actual_result() {
        assert!(!privilege_adjustment_failed(1, ERROR_SUCCESS));
        assert!(privilege_adjustment_failed(1, ERROR_NOT_ALL_ASSIGNED));
        assert!(privilege_adjustment_failed(0, ERROR_SUCCESS));
    }

    #[test]
    fn operation_outcomes_distinguish_failure_and_partial_success() {
        assert!(Operations::default().finish().is_err());
        let mut failed = Operations::default();
        failed.record(Err("first failure".into()));
        failed.record(Err("second failure".into()));
        let error = failed.finish().unwrap_err();
        assert!(error.contains("first failure"));
        assert!(error.contains("second failure"));

        let mut partial = Operations::default();
        partial.record(Ok(()));
        partial.record(Err("command failed".into()));
        let note = partial.finish().unwrap();
        assert!(note.starts_with("部分完成"));
        assert!(note.contains("command failed"));

        let mut completed = Operations::default();
        completed.record(Ok(()));
        assert_eq!(completed.finish().unwrap(), "Completed");
    }

    #[test]
    fn formats_memory_trim_from_one_post_trim_sample() {
        let report = MemoryTrimReport {
            note: "Completed".into(),
            reclaimed_mib: 1280.0,
            after_avail_mib: 12800.0,
            after_total_mib: Some(32768.0),
            ..Default::default()
        };
        assert_eq!(trim_result_title(&report), "内存清理完成");
        assert_eq!(
            format_trim_osd_subtitle(&report),
            "已清理 1.25 GB · 已用 19.5 GB（61%）"
        );
    }

    #[test]
    fn formats_small_and_zero_amounts_without_inventing_a_megabyte() {
        assert_eq!(format_memory_mib(0.0), "0 B");
        assert_eq!(format_memory_mib(1.0 / 1048576.0), "1 B");
        assert_eq!(format_memory_mib(0.5 / 1024.0), "512 B");
        assert_eq!(format_memory_mib(0.5), "512 KB");
        assert_eq!(format_memory_mib(512.4), "512.4 MB");
        assert_eq!(format_memory_mib(1024.0), "1 GB");
        let report = MemoryTrimReport {
            note: "Completed".into(),
            after_total_mib: Some(1024.0),
            ..Default::default()
        };
        assert_eq!(
            format_trim_osd_subtitle(&report),
            "已清理 0 B · 已用 1 GB（100%）"
        );
        let mut empty = report;
        empty.after_avail_mib = 1024.0;
        assert_eq!(format_trim_osd_subtitle(&empty), "已清理 0 B · 已用 0 B（0%）");
        empty.after_avail_mib = 1023.0;
        assert_eq!(format_trim_osd_subtitle(&empty), "已清理 0 B · 已用 1 MB（<1%）");
    }

    #[test]
    fn missing_samples_and_operation_outcomes_are_distinct() {
        let failed = MemoryTrimReport {
            note: "ElevationRequired".into(),
            ..Default::default()
        };
        assert_eq!(trim_result_title(&failed), "内存清理失败");
        assert_eq!(format_trim_osd_subtitle(&failed), "清理量和已用内存未知");
        let partial = MemoryTrimReport {
            note: "部分完成：整理后读取可用内存失败".into(),
            ..Default::default()
        };
        assert_eq!(trim_result_title(&partial), "内存清理部分完成");
        assert_eq!(format_trim_osd_subtitle(&partial), "清理量和已用内存未知");
        let partial_with_sample = MemoryTrimReport {
            note: "部分完成：操作失败".into(),
            reclaimed_mib: 0.25,
            after_avail_mib: 2.0,
            after_total_mib: Some(1024.0),
            ..Default::default()
        };
        assert_eq!(trim_result_title(&partial_with_sample), "内存清理部分完成");
        assert_eq!(
            format_trim_osd_subtitle(&partial_with_sample),
            "已清理 256 KB · 已用 1022 MB（>99%）"
        );
    }

    #[test]
    fn handles_invalid_totals_and_older_serialized_reports() {
        let report = MemoryTrimReport {
            note: "Completed".into(),
            reclaimed_mib: 1.0,
            after_avail_mib: 2.0,
            after_total_mib: Some(0.0),
            ..Default::default()
        };
        for total in [0.0, 1.0, f64::NAN, f64::INFINITY] {
            let invalid = MemoryTrimReport { after_total_mib: Some(total), ..report.clone() };
            assert_eq!(format_trim_osd_subtitle(&invalid), "已清理 1 MB · 已用内存未知");
        }
        let mut value = serde_json::to_value(&report).unwrap();
        value.as_object_mut().unwrap().remove("after_total_mib");
        let old: MemoryTrimReport = serde_json::from_value(value).unwrap();
        assert_eq!(old.after_total_mib, None);
        assert_eq!(format_trim_osd_subtitle(&old), "清理量和已用内存未知");
    }
}
