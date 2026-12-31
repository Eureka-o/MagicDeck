//! Native Windows memory reclamation engine modeled after Mem Reduct's 8-region NT pipeline.
//!
//! Tier mapping:
//! - Tier 1 (Light, non-elevated): per-process `EmptyWorkingSet` on current-session user processes
//!   (excluding MagicDeck, foreground window, active game PIDs, and core OS/anti-cheat processes).
//! - Tier 2 (Standard, elevated): Mem Reduct default mask (`WORKING_SET | SYSTEM_FILE_CACHE |
//!   MODIFIED_FILE_CACHE | STANDBY_PRIORITY0 | REGISTRY_CACHE | COMBINE_MEMORY_LISTS`), avoiding
//!   freeze-prone full modified/standby flushes while preserving per-process game exclusions when
//!   `extra_excluded_pids` is non-empty.
//! - Tier 3 (Deep, elevated): Mem Reduct full mask (all 8 regions, adding `MODIFIED_LIST` flush
//!   and full `STANDBY_LIST` purge in Mem Reduct's exact kernel execution order).
//! - In-game standby guard: dedicated ultra-low-overhead `STANDBY_PRIORITY0`-only path when
//!   elevated so 30-second gameplay checks never trigger working-set dumps or disk flushes.
use crate::maintenance::logger;
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::sys_util::{last_error, wide, Handle};
use serde::{Deserialize, Serialize};
use std::{
    ffi::c_void,
    mem::{size_of, zeroed},
    path::Path,
    ptr::{null, null_mut},
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::{
        GetLastError, SetLastError, ERROR_NOT_ALL_ASSIGNED, ERROR_SUCCESS, HANDLE,
        INVALID_HANDLE_VALUE,
    },
    Security::{
        AdjustTokenPrivileges, EqualSid, GetTokenInformation, LookupPrivilegeValueW, TokenUser,
        SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER,
    },
    Storage::FileSystem::{
        CreateFileW, GetDriveTypeW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    },
    System::{
        LibraryLoader::{GetModuleHandleW, GetProcAddress},
        ProcessStatus::{
            EmptyWorkingSet, EnumProcesses, K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        },
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::{
            GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
            QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA,
        },
    },
    UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
};

#[link(name = "kernel32")]
extern "system" {
    fn ProcessIdToSessionId(dw_process_id: u32, p_session_id: *mut u32) -> i32;
    fn FindFirstVolumeW(lpsz_volume_name: *mut u16, cch_buffer_length: u32) -> HANDLE;
    fn FindNextVolumeW(
        h_find_volume: HANDLE,
        lpsz_volume_name: *mut u16,
        cch_buffer_length: u32,
    ) -> i32;
    fn FindVolumeClose(h_find_volume: HANDLE) -> i32;
    fn GetVolumeInformationW(
        lp_root_path_name: *const u16,
        lp_volume_name_buffer: *mut u16,
        n_volume_name_size: u32,
        lp_volume_serial_number: *mut u32,
        lp_maximum_component_length: *mut u32,
        lp_file_system_flags: *mut u32,
        lp_file_system_name_buffer: *mut u16,
        n_file_system_name_size: u32,
    ) -> i32;
    fn FlushFileBuffers(h_file: HANDLE) -> i32;
}

/// Bitmask matching Mem Reduct's `REDUCT_*` memory cleanup regions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CleanMask(u32);

impl CleanMask {
    pub const EMPTY: Self = Self(0);
    pub const WORKING_SET: Self = Self(0x01);
    pub const SYSTEM_FILE_CACHE: Self = Self(0x02);
    pub const STANDBY_PRIORITY0: Self = Self(0x04);
    pub const STANDBY_LIST: Self = Self(0x08);
    pub const MODIFIED_LIST: Self = Self(0x10);
    pub const COMBINE_MEMORY_LISTS: Self = Self(0x20);
    pub const REGISTRY_CACHE: Self = Self(0x40);
    pub const MODIFIED_FILE_CACHE: Self = Self(0x80);

    /// Mem Reduct `REDUCT_MASK_DEFAULT`: smooth high-yield reclamation without full
    /// modified-page or full standby-list stalls.
    pub const DEFAULT: Self = Self(
        Self::WORKING_SET.0
            | Self::SYSTEM_FILE_CACHE.0
            | Self::STANDBY_PRIORITY0.0
            | Self::COMBINE_MEMORY_LISTS.0
            | Self::REGISTRY_CACHE.0
            | Self::MODIFIED_FILE_CACHE.0,
    );

    /// Mem Reduct `REDUCT_MASK_ALL`: complete 8-region deep reclamation.
    pub const ALL: Self = Self(
        Self::WORKING_SET.0
            | Self::SYSTEM_FILE_CACHE.0
            | Self::STANDBY_PRIORITY0.0
            | Self::STANDBY_LIST.0
            | Self::MODIFIED_LIST.0
            | Self::COMBINE_MEMORY_LISTS.0
            | Self::REGISTRY_CACHE.0
            | Self::MODIFIED_FILE_CACHE.0,
    );

    /// Game-launch safe standard reclamation: skips full-disk `FlushFileBuffers`,
    /// `SystemFileCache` flush, and CPU-heavy `CombineMemoryLists` during asset loading.
    pub const GAME_LAUNCH_STANDARD: Self =
        Self(Self::WORKING_SET.0 | Self::STANDBY_PRIORITY0.0 | Self::REGISTRY_CACHE.0);

    /// Regions that can cause brief disk I/O or page-fault stalls during active workloads.
    pub const FREEZES: Self = Self(Self::STANDBY_LIST.0 | Self::MODIFIED_LIST.0);

    #[inline]
    pub const fn bits(self) -> u32 {
        self.0
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

pub fn mask_for_tier(tier: u8) -> CleanMask {
    match tier {
        1 => CleanMask::WORKING_SET,
        2 => CleanMask::DEFAULT,
        3 => CleanMask::ALL,
        _ => CleanMask::EMPTY,
    }
}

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
    #[serde(default)]
    pub executed_regions_mask: u32,
    #[serde(default)]
    pub flushed_volumes: u32,
    #[serde(default)]
    pub pages_combined: u64,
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
    format!(
        "已清理 {reclaimed} · 已用 {}（{usage}）",
        format_memory_mib(used)
    )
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

// ---- NT system information constants & ABI structures (verified against ntapi.h) ----

const SYSTEM_FILE_CACHE_INFORMATION: u32 = 21;
const SYSTEM_MEMORY_LIST_INFORMATION: u32 = 80;
const SYSTEM_FILE_CACHE_INFORMATION_EX: u32 = 81;
const SYSTEM_COMBINE_PHYSICAL_MEMORY_INFORMATION: u32 = 130;
const SYSTEM_REGISTRY_RECONCILIATION_INFORMATION: u32 = 155;

const MEMORY_EMPTY_WORKING_SETS: u32 = 2;
const MEMORY_FLUSH_MODIFIED_LIST: u32 = 3;
const MEMORY_PURGE_STANDBY_LIST: u32 = 4;
const MEMORY_PURGE_LOW_PRIORITY_STANDBY_LIST: u32 = 5;

const STATUS_UNSUCCESSFUL: i32 = 0xC000_0001u32 as i32;
const STATUS_NOT_IMPLEMENTED: i32 = 0xC000_0002u32 as i32;
const STATUS_INVALID_INFO_CLASS: i32 = 0xC000_0003u32 as i32;
const STATUS_NOT_SUPPORTED: i32 = 0xC000_00BBu32 as i32;

const DRIVE_FIXED: u32 = 3;
const FILE_WRITE_DATA: u32 = 0x0002;
const SYNCHRONIZE: u32 = 0x0010_0000;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
const FILE_READ_ONLY_VOLUME: u32 = 0x0008_0000;

/// Minimum working-set size for per-process `EmptyWorkingSet` trimming.
const MIN_TRIM_WS_BYTES: usize = 4 * 1024 * 1024;

#[repr(C)]
struct SystemFileCacheInformation {
    current_size: usize,
    peak_size: usize,
    page_fault_count: u32,
    minimum_working_set: usize,
    maximum_working_set: usize,
    current_size_including_transition_in_pages: usize,
    peak_size_including_transition_in_pages: usize,
    transition_repurpose_count: u32,
    flags: u32,
}

#[repr(C)]
struct MemoryCombineInformationEx {
    handle: HANDLE,
    pages_combined: usize,
    flags: u32,
}

type NtSetSystemInformationFn = unsafe extern "system" fn(u32, *mut c_void, u32) -> i32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CleanupStep {
    WorkingSet,
    SystemFileCache,
    ModifiedFileCache,
    ModifiedList,
    StandbyList,
    StandbyPriority0,
    RegistryCache,
    CombineMemoryLists,
}

/// Returns the ordered Mem Reduct execution sequence for a requested cleanup mask.
fn ordered_steps(mask: CleanMask) -> Vec<CleanupStep> {
    const ORDER: &[(CleanMask, CleanupStep)] = &[
        (CleanMask::WORKING_SET, CleanupStep::WorkingSet),
        (CleanMask::SYSTEM_FILE_CACHE, CleanupStep::SystemFileCache),
        (
            CleanMask::MODIFIED_FILE_CACHE,
            CleanupStep::ModifiedFileCache,
        ),
        (CleanMask::MODIFIED_LIST, CleanupStep::ModifiedList),
        (CleanMask::STANDBY_LIST, CleanupStep::StandbyList),
        (CleanMask::STANDBY_PRIORITY0, CleanupStep::StandbyPriority0),
        (CleanMask::REGISTRY_CACHE, CleanupStep::RegistryCache),
        (
            CleanMask::COMBINE_MEMORY_LISTS,
            CleanupStep::CombineMemoryLists,
        ),
    ];
    ORDER
        .iter()
        .filter_map(|&(flag, step)| mask.contains(flag).then_some(step))
        .collect()
}

fn is_info_class_fallback_status(status: i32) -> bool {
    matches!(status, STATUS_INVALID_INFO_CLASS | STATUS_NOT_IMPLEMENTED)
}

fn is_optional_nt_unsupported(status: i32, allow_unsuccessful: bool) -> bool {
    matches!(
        status,
        STATUS_INVALID_INFO_CLASS | STATUS_NOT_IMPLEMENTED | STATUS_NOT_SUPPORTED
    ) || (allow_unsuccessful && status == STATUS_UNSUCCESSFUL)
}

fn load_nt_set_system_information() -> Result<NtSetSystemInformationFn, String> {
    unsafe {
        let module = GetModuleHandleW(wide("ntdll.dll").as_ptr());
        if module.is_null() {
            return Err(last_error());
        }
        let symbol = GetProcAddress(module, c"NtSetSystemInformation".as_ptr().cast())
            .ok_or_else(|| "NtSetSystemInformation unavailable".to_owned())?;
        Ok(std::mem::transmute::<_, NtSetSystemInformationFn>(symbol))
    }
}

fn nt_memory_list_command(nt_set: NtSetSystemInformationFn, cmd: u32) -> Result<(), String> {
    let mut command = cmd;
    let status = unsafe {
        nt_set(
            SYSTEM_MEMORY_LIST_INFORMATION,
            (&mut command as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };
    if status < 0 {
        return Err(format!(
            "NtSetSystemInformation(80, {cmd}) failed: {status:#010x}"
        ));
    }
    Ok(())
}

fn nt_flush_system_file_cache(nt_set: NtSetSystemInformationFn) -> Result<(), String> {
    let mut sfci: SystemFileCacheInformation = unsafe { zeroed() };
    sfci.minimum_working_set = usize::MAX;
    sfci.maximum_working_set = usize::MAX;

    let mut status = unsafe {
        nt_set(
            SYSTEM_FILE_CACHE_INFORMATION_EX,
            (&mut sfci as *mut SystemFileCacheInformation).cast::<c_void>(),
            size_of::<SystemFileCacheInformation>() as u32,
        )
    };
    if is_info_class_fallback_status(status) {
        status = unsafe {
            nt_set(
                SYSTEM_FILE_CACHE_INFORMATION,
                (&mut sfci as *mut SystemFileCacheInformation).cast::<c_void>(),
                size_of::<SystemFileCacheInformation>() as u32,
            )
        };
    }
    if status < 0 {
        return Err(format!(
            "SystemFileCacheInformationEx failed: {status:#010x}"
        ));
    }
    Ok(())
}

enum OptionalNtResult {
    Executed(u64),
    Unsupported(i32),
}

fn nt_reconcile_registry_cache(
    nt_set: NtSetSystemInformationFn,
) -> Result<OptionalNtResult, String> {
    let status = unsafe { nt_set(SYSTEM_REGISTRY_RECONCILIATION_INFORMATION, null_mut(), 0) };
    if status >= 0 {
        Ok(OptionalNtResult::Executed(0))
    } else if is_optional_nt_unsupported(status, false) {
        Ok(OptionalNtResult::Unsupported(status))
    } else {
        Err(format!(
            "SystemRegistryReconciliationInformation failed: {status:#010x}"
        ))
    }
}

fn nt_combine_physical_memory(
    nt_set: NtSetSystemInformationFn,
) -> Result<OptionalNtResult, String> {
    let mut combine: MemoryCombineInformationEx = unsafe { zeroed() };
    let status = unsafe {
        nt_set(
            SYSTEM_COMBINE_PHYSICAL_MEMORY_INFORMATION,
            (&mut combine as *mut MemoryCombineInformationEx).cast::<c_void>(),
            size_of::<MemoryCombineInformationEx>() as u32,
        )
    };
    if status >= 0 {
        Ok(OptionalNtResult::Executed(combine.pages_combined as u64))
    } else if is_optional_nt_unsupported(status, true) {
        Ok(OptionalNtResult::Unsupported(status))
    } else {
        Err(format!(
            "SystemCombinePhysicalMemoryInformation failed: {status:#010x}"
        ))
    }
}

struct VolumeFindHandle(HANDLE);

impl Drop for VolumeFindHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                FindVolumeClose(self.0);
            }
        }
    }
}

/// Converts a `FindFirstVolumeW` / `FindNextVolumeW` buffer (`\\?\Volume{...}\`) into the
/// trailing-backslash-free NUL-terminated path expected by `CreateFileW` for volume flushing.
fn volume_device_path(buf: &[u16]) -> Option<Vec<u16>> {
    let len = buf.iter().position(|&ch| ch == 0)?;
    if len < 12 || buf[len - 1] != b'\\' as u16 {
        return None;
    }
    const PREFIX: &[u16] = &[
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'V' as u16,
        b'o' as u16,
        b'l' as u16,
        b'u' as u16,
        b'm' as u16,
        b'e' as u16,
        b'{' as u16,
    ];
    if !buf[..len].starts_with(PREFIX) {
        return None;
    }
    let mut path = Vec::with_capacity(len);
    path.extend_from_slice(&buf[..len - 1]);
    path.push(0);
    Some(path)
}

/// Flushes dirty file-system buffers on writable local fixed volumes (`DRIVE_FIXED` only).
/// Skips removable media, CD-ROMs, network shares, virtual RAM disks, and read-only partitions.
fn flush_volume_caches() -> u32 {
    let mut buf = [0u16; 1024];
    let raw = unsafe { FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as u32) };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return 0;
    }
    let find = VolumeFindHandle(raw);
    let mut flushed = 0u32;

    loop {
        if let Some(dev_path) = volume_device_path(&buf) {
            let drive_type = unsafe { GetDriveTypeW(buf.as_ptr()) };
            if drive_type == DRIVE_FIXED {
                let mut fs_flags = 0u32;
                let info_ok = unsafe {
                    GetVolumeInformationW(
                        buf.as_ptr(),
                        null_mut(),
                        0,
                        null_mut(),
                        null_mut(),
                        &mut fs_flags,
                        null_mut(),
                        0,
                    )
                };
                let is_read_only = info_ok != 0 && (fs_flags & FILE_READ_ONLY_VOLUME) != 0;
                if !is_read_only {
                    let h = unsafe {
                        CreateFileW(
                            dev_path.as_ptr(),
                            FILE_WRITE_DATA | SYNCHRONIZE,
                            FILE_SHARE_READ | FILE_SHARE_WRITE,
                            null(),
                            OPEN_EXISTING,
                            FILE_ATTRIBUTE_NORMAL,
                            null_mut(),
                        )
                    };
                    if !h.is_null() && h != INVALID_HANDLE_VALUE {
                        let handle = Handle(h);
                        if unsafe { FlushFileBuffers(handle.0) } != 0 {
                            flushed += 1;
                        }
                    }
                }
            }
        }
        buf[0] = 0;
        if unsafe { FindNextVolumeW(find.0, buf.as_mut_ptr(), buf.len() as u32) } == 0 {
            break;
        }
    }
    flushed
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
    stem.starts_with("magicdeck")
        || crate::features::process_arbiter::CRITICAL_EXCLUDED_EXES
            .iter()
            .any(|&e| e == lower || e == stem || e.strip_suffix(".exe") == Some(stem))
        || matches!(
            stem,
            "memcompression"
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
                | "gameinputsvc"
                | "battleye"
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

/// Skip tiny processes below `MIN_TRIM_WS_BYTES` or processes with unreadable working sets.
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

#[allow(clippy::too_many_arguments)]
fn trim_candidate(
    pid: u32,
    current_pid: u32,
    session: u32,
    own: Option<&[usize]>,
    foreground: u32,
    extra_excluded_pids: &[u32],
    app_dir: &Path,
    cross_session_and_users: bool,
) -> CandidateResult {
    unsafe {
        if should_skip_pid(pid, current_pid, foreground, extra_excluded_pids) {
            return CandidateResult::Skipped;
        }
        if !cross_session_and_users {
            let mut id = 0;
            if ProcessIdToSessionId(pid, &mut id) == 0 || id != session {
                return CandidateResult::Skipped;
            }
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
        if let Some(own_sid) = own {
            let Ok(user) = owner(h.0) else {
                return CandidateResult::Skipped;
            };
            if EqualSid(
                (*own_sid.as_ptr().cast::<TOKEN_USER>()).User.Sid,
                (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid,
            ) == 0
            {
                return CandidateResult::Skipped;
            }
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

fn trim_per_process_working_sets(
    report: &mut MemoryTrimReport,
    extra_excluded_pids: &[u32],
    cross_session_and_users: bool,
    operations: &mut Operations,
) -> Result<(), String> {
    let _debug_guard = if cross_session_and_users {
        enable_privilege("SeDebugPrivilege").ok()
    } else {
        None
    };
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
    if !cross_session_and_users && unsafe { ProcessIdToSessionId(current_pid, &mut session) } == 0 {
        return Err(last_error());
    }
    let own = if cross_session_and_users {
        None
    } else {
        Some(owner(unsafe { GetCurrentProcess() })?)
    };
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
        ids.resize(ids.len() * 2, 0);
    }
    for pid in ids {
        match trim_candidate(
            pid,
            current_pid,
            session,
            own.as_deref(),
            foreground,
            extra_excluded_pids,
            app_dir,
            cross_session_and_users,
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
    if report.trimmed_processes > 0 {
        report.executed_regions_mask |= CleanMask::WORKING_SET.bits();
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

fn resolve_effective_tier(tier: u8, privileged: bool) -> u8 {
    // Do not silently normalize invalid wire inputs.
    if tier == 0 {
        effective_trim_tier(tier, privileged)
    } else {
        tier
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

fn mask_requires_profile_privilege(mask: CleanMask, use_kernel_working_set: bool) -> bool {
    (use_kernel_working_set && mask.contains(CleanMask::WORKING_SET))
        || mask.contains(CleanMask::MODIFIED_LIST)
        || mask.contains(CleanMask::STANDBY_LIST)
        || mask.contains(CleanMask::STANDBY_PRIORITY0)
        || mask.contains(CleanMask::COMBINE_MEMORY_LISTS)
}

fn mask_uses_nt_api(mask: CleanMask, use_kernel_working_set: bool) -> bool {
    mask_requires_profile_privilege(mask, use_kernel_working_set)
        || mask.contains(CleanMask::SYSTEM_FILE_CACHE)
        || mask.contains(CleanMask::REGISTRY_CACHE)
}

fn perform_with_mask(
    report: &mut MemoryTrimReport,
    mask: CleanMask,
    privileged: bool,
    extra_excluded_pids: &[u32],
) -> Result<String, String> {
    if mask.is_empty() {
        return Err("无效的内存清理掩码".into());
    }
    let use_kernel_ws = privileged && report.tier >= 2 && extra_excluded_pids.is_empty();
    let needs_profile = mask_requires_profile_privilege(mask, use_kernel_ws);
    let needs_quota = mask.contains(CleanMask::SYSTEM_FILE_CACHE);
    let needs_nt = mask_uses_nt_api(mask, use_kernel_ws);

    if (needs_profile || needs_quota || mask.contains(CleanMask::REGISTRY_CACHE)) && !privileged {
        return Err("ElevationRequired: system memory purge requires elevation".into());
    }

    let mut operations = Operations::default();
    let _profile_guard = if needs_profile {
        Some(enable_privilege("SeProfileSingleProcessPrivilege")?)
    } else {
        None
    };
    let quota_enabled = if needs_quota {
        match enable_privilege("SeIncreaseQuotaPrivilege") {
            Ok(guard) => Some(guard),
            Err(error) => {
                operations.record(Err(format!("quota privilege: {error}")));
                None
            }
        }
    } else {
        None
    };
    let nt_set = if needs_nt {
        Some(load_nt_set_system_information()?)
    } else {
        None
    };

    for step in ordered_steps(mask) {
        match step {
            CleanupStep::WorkingSet => {
                if use_kernel_ws {
                    match nt_memory_list_command(nt_set.unwrap(), MEMORY_EMPTY_WORKING_SETS) {
                        Ok(()) => {
                            report.executed_regions_mask |= CleanMask::WORKING_SET.bits();
                            operations.record(Ok(()));
                        }
                        Err(error) => {
                            logger::warn(&format!(
                                "MemoryTrim: kernel MemoryEmptyWorkingSets failed ({error}); falling back to per-process trim"
                            ));
                            operations.record(Err(error));
                            if let Err(fallback_err) = trim_per_process_working_sets(
                                report,
                                extra_excluded_pids,
                                true,
                                &mut operations,
                            ) {
                                operations
                                    .record(Err(format!("working-set fallback: {fallback_err}")));
                            }
                        }
                    }
                } else if let Err(error) = trim_per_process_working_sets(
                    report,
                    extra_excluded_pids,
                    privileged,
                    &mut operations,
                ) {
                    operations.record(Err(format!("working-set: {error}")));
                }
            }
            CleanupStep::SystemFileCache => {
                if quota_enabled.is_some() {
                    match nt_flush_system_file_cache(nt_set.unwrap()) {
                        Ok(()) => {
                            report.executed_regions_mask |= CleanMask::SYSTEM_FILE_CACHE.bits();
                            operations.record(Ok(()));
                        }
                        Err(error) => operations.record(Err(error)),
                    }
                }
            }
            CleanupStep::ModifiedFileCache => {
                let flushed = flush_volume_caches();
                report.flushed_volumes = flushed;
                if flushed > 0 {
                    report.executed_regions_mask |= CleanMask::MODIFIED_FILE_CACHE.bits();
                    operations.record(Ok(()));
                } else {
                    logger::warn("MemoryTrim: no writable fixed volumes flushed");
                    operations.record(Err("未刷新任何可写本地卷缓存".into()));
                }
            }
            CleanupStep::ModifiedList => {
                match nt_memory_list_command(nt_set.unwrap(), MEMORY_FLUSH_MODIFIED_LIST) {
                    Ok(()) => {
                        report.executed_regions_mask |= CleanMask::MODIFIED_LIST.bits();
                        operations.record(Ok(()));
                    }
                    Err(error) => operations.record(Err(error)),
                }
            }
            CleanupStep::StandbyList => {
                match nt_memory_list_command(nt_set.unwrap(), MEMORY_PURGE_STANDBY_LIST) {
                    Ok(()) => {
                        report.executed_regions_mask |= CleanMask::STANDBY_LIST.bits();
                        operations.record(Ok(()));
                    }
                    Err(error) => operations.record(Err(error)),
                }
            }
            CleanupStep::StandbyPriority0 => {
                match nt_memory_list_command(
                    nt_set.unwrap(),
                    MEMORY_PURGE_LOW_PRIORITY_STANDBY_LIST,
                ) {
                    Ok(()) => {
                        report.executed_regions_mask |= CleanMask::STANDBY_PRIORITY0.bits();
                        operations.record(Ok(()));
                    }
                    Err(error) => operations.record(Err(error)),
                }
            }
            CleanupStep::RegistryCache => match nt_reconcile_registry_cache(nt_set.unwrap()) {
                Ok(OptionalNtResult::Executed(_)) => {
                    report.executed_regions_mask |= CleanMask::REGISTRY_CACHE.bits();
                    operations.record(Ok(()));
                }
                Ok(OptionalNtResult::Unsupported(status)) => {
                    logger::info(&format!(
                        "MemoryTrim: registry cache reconciliation unsupported on host ({status:#010x}); skipped"
                    ));
                }
                Err(error) => operations.record(Err(error)),
            },
            CleanupStep::CombineMemoryLists => match nt_combine_physical_memory(nt_set.unwrap()) {
                Ok(OptionalNtResult::Executed(pages)) => {
                    report.pages_combined = pages;
                    report.executed_regions_mask |= CleanMask::COMBINE_MEMORY_LISTS.bits();
                    operations.record(Ok(()));
                }
                Ok(OptionalNtResult::Unsupported(status)) => {
                    logger::info(&format!(
                        "MemoryTrim: physical page combining unsupported or disabled ({status:#010x}); skipped"
                    ));
                }
                Err(error) => operations.record(Err(error)),
            },
        }
    }

    let _ = quota_enabled;
    operations.finish()
}

fn run_optimization_with_mask_locked(
    report: &mut MemoryTrimReport,
    mask: CleanMask,
    privileged: bool,
    extra_excluded_pids: &[u32],
) -> Result<(), String> {
    validate_tier(report.tier, privileged)?;
    let (before, _) = available()?;
    report.before_avail_mib = before;
    report.note = perform_with_mask(report, mask, privileged, extra_excluded_pids)?;
    match available() {
        Ok((after, total)) => {
            report.after_avail_mib = after;
            report.after_total_mib = Some(total);
            report.reclaimed_mib = (after - before).max(0.);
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

fn run_optimization_with_mask(
    report: &mut MemoryTrimReport,
    mask: CleanMask,
    privileged: bool,
    extra_excluded_pids: &[u32],
) -> Result<(), String> {
    validate_tier(report.tier, privileged)?;
    // The main window and the tray can be separate processes.
    let _guard = crate::native::win32::SingleInstanceGuard::acquire(r"Local\MagicDeck.MemoryTrim")
        .ok_or_else(|| "无法独占内存清理任务，请稍后再试".to_owned())?;
    run_optimization_with_mask_locked(report, mask, privileged, extra_excluded_pids)
}

fn run_optimization(
    report: &mut MemoryTrimReport,
    privileged: bool,
    extra_excluded_pids: &[u32],
) -> Result<(), String> {
    let mask = mask_for_tier(report.tier);
    run_optimization_with_mask(report, mask, privileged, extra_excluded_pids)
}

fn log_trim_summary(report: &MemoryTrimReport) {
    logger::info(&format!(
        "MemoryTrim: tier={} mask={:#04x} reclaimed={:.1} MiB avail={:.1}->{:.1} MiB trimmed={} volumes={} combined_pages={} elapsed={}ms note={}",
        report.tier,
        report.executed_regions_mask,
        report.reclaimed_mib,
        report.before_avail_mib,
        report.after_avail_mib,
        report.trimmed_processes,
        report.flushed_volumes,
        report.pages_combined,
        report.elapsed_ms,
        report.note
    ));
}

fn effective_excluded_pids(extra_excluded_pids: &[u32]) -> Vec<u32> {
    if extra_excluded_pids.is_empty() {
        crate::features::process_arbiter::active_game_protected_pids()
    } else {
        extra_excluded_pids.to_vec()
    }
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
    let excluded_pids = effective_excluded_pids(extra_excluded_pids);
    run_optimization(&mut report, privileged, &excluded_pids)?;
    report.elapsed_ms = start.elapsed().as_millis() as u64;
    log_trim_summary(&report);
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
    let excluded_pids = effective_excluded_pids(extra_excluded_pids);
    if let Err(error) = run_optimization(&mut report, privileged, &excluded_pids) {
        report.note = error;
    }
    report.elapsed_ms = start.elapsed().as_millis() as u64;
    log_trim_summary(&report);
    report
}

fn game_launch_mask_for_tier(tier: u8, privileged: bool) -> (u8, CleanMask) {
    let eff = effective_trim_tier(tier, privileged);
    let mask = match eff {
        1 => CleanMask::WORKING_SET,
        2 => CleanMask::GAME_LAUNCH_STANDARD,
        3 => CleanMask::ALL,
        _ => CleanMask::WORKING_SET,
    };
    (eff, mask)
}

/// Game-launch memory reclamation: skips full-disk `FlushFileBuffers` and CPU-heavy
/// `CombineMemoryLists` at Tier 2, and returns a graceful non-error report if another trim holds
/// `Local\MagicDeck.MemoryTrim`.
pub fn optimize_game_launch_memory(
    tier: u8,
    privileged: bool,
    extra_excluded_pids: &[u32],
) -> MemoryTrimReport {
    let start = Instant::now();
    let (eff_tier, mask) = game_launch_mask_for_tier(tier, privileged);
    let mut report = MemoryTrimReport {
        tier: eff_tier,
        ..Default::default()
    };
    let Some(_guard) =
        crate::native::win32::SingleInstanceGuard::acquire(r"Local\MagicDeck.MemoryTrim")
    else {
        report.reclaimed_mib = 0.0;
        report.note = "已有内存清理任务执行中，已跳过重复整理".into();
        report.elapsed_ms = start.elapsed().as_millis() as u64;
        log_trim_summary(&report);
        return report;
    };
    if let Err(error) =
        run_optimization_with_mask_locked(&mut report, mask, privileged, extra_excluded_pids)
    {
        report.note = error;
    }
    report.elapsed_ms = start.elapsed().as_millis() as u64;
    log_trim_summary(&report);
    report
}

pub fn optimize_memory(tier: u8, privileged: bool) -> MemoryTrimReport {
    optimize_memory_with_exclusions(tier, privileged, &[])
}

/// Ultra-low-overhead periodic standby guard for active gameplay (ISLC-style):
/// when elevated, purges ONLY the priority-0 standby list without touching process working sets,
/// volume file buffers, modified pages, or page combining; skips periodic working-set churn when
/// non-elevated so background/voice apps are not repeatedly paged out during gameplay.
pub fn optimize_standby_guard(privileged: bool, extra_excluded_pids: &[u32]) -> MemoryTrimReport {
    let start = Instant::now();
    if !privileged {
        return MemoryTrimReport {
            tier: 1,
            elapsed_ms: start.elapsed().as_millis() as u64,
            note: "非管理员模式下已跳过定时工作集清理".into(),
            ..Default::default()
        };
    }
    let mut report = MemoryTrimReport {
        tier: 2,
        ..Default::default()
    };
    if let Err(error) = run_optimization_with_mask(
        &mut report,
        CleanMask::STANDBY_PRIORITY0,
        true,
        extra_excluded_pids,
    ) {
        report.note = error;
    }
    report.elapsed_ms = start.elapsed().as_millis() as u64;
    log_trim_summary(&report);
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[test]
    fn protects_processes() {
        for name in [
            "GaMeBar.exe",
            "GamingServices.exe",
            "EXPLORER.EXE",
            "MagicDeck.UI.exe",
            "lsass",
            "MemCompression",
            "OSD_Daemon.exe",
            "vgc",
            "EasyAntiCheat_EOS.exe",
            "BEService.exe",
            "BEDaisy.exe",
            "vgtray.exe",
            "SGuard64.exe",
            "SGuardSvc64.exe",
            "ace-tray.exe",
            "GameInputRedistService.exe",
            "GameInputRawInputProxy.exe",
            "NVDisplay.Container.exe",
            "Discord.exe",
            "KOOK.exe",
            "RTSS.exe",
            "conhost.exe",
            "RuntimeBroker.exe",
        ] {
            assert!(excluded(name), "expected {name} to be protected");
        }
        assert!(!excluded("editor.exe"));
        assert!(!excluded("gameplay_recorder.exe"));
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
    fn tier_masks_and_execution_order_match_mem_reduct() {
        assert_eq!(mask_for_tier(1), CleanMask::WORKING_SET);
        assert_eq!(mask_for_tier(2), CleanMask::DEFAULT);
        assert_eq!(mask_for_tier(3), CleanMask::ALL);
        assert_eq!(mask_for_tier(0), CleanMask::EMPTY);

        // Tier 2 mirrors Mem Reduct default: smooth regions, excludes freeze-prone flushes.
        assert!(!mask_for_tier(2).contains(CleanMask::MODIFIED_LIST));
        assert!(!mask_for_tier(2).contains(CleanMask::STANDBY_LIST));
        assert_eq!(
            CleanMask::ALL.without(CleanMask::FREEZES),
            CleanMask::DEFAULT
        );

        // Tier 3 mirrors Mem Reduct full order: WS -> FileCache -> VolFlush -> Modified -> Standby -> StandbyP0 -> Registry -> Combine.
        assert_eq!(
            ordered_steps(mask_for_tier(3)),
            vec![
                CleanupStep::WorkingSet,
                CleanupStep::SystemFileCache,
                CleanupStep::ModifiedFileCache,
                CleanupStep::ModifiedList,
                CleanupStep::StandbyList,
                CleanupStep::StandbyPriority0,
                CleanupStep::RegistryCache,
                CleanupStep::CombineMemoryLists,
            ]
        );
        assert_eq!(
            ordered_steps(mask_for_tier(2)),
            vec![
                CleanupStep::WorkingSet,
                CleanupStep::SystemFileCache,
                CleanupStep::ModifiedFileCache,
                CleanupStep::StandbyPriority0,
                CleanupStep::RegistryCache,
                CleanupStep::CombineMemoryLists,
            ]
        );
        assert_eq!(
            ordered_steps(CleanMask::STANDBY_PRIORITY0),
            vec![CleanupStep::StandbyPriority0]
        );
    }

    #[test]
    fn game_launch_standard_mask_skips_disk_flush_and_page_combining() {
        assert!(CleanMask::GAME_LAUNCH_STANDARD.contains(CleanMask::WORKING_SET));
        assert!(CleanMask::GAME_LAUNCH_STANDARD.contains(CleanMask::STANDBY_PRIORITY0));
        assert!(CleanMask::GAME_LAUNCH_STANDARD.contains(CleanMask::REGISTRY_CACHE));
        assert!(!CleanMask::GAME_LAUNCH_STANDARD.contains(CleanMask::MODIFIED_FILE_CACHE));
        assert!(!CleanMask::GAME_LAUNCH_STANDARD.contains(CleanMask::SYSTEM_FILE_CACHE));
        assert!(!CleanMask::GAME_LAUNCH_STANDARD.contains(CleanMask::COMBINE_MEMORY_LISTS));
        assert!(!CleanMask::GAME_LAUNCH_STANDARD.contains(CleanMask::MODIFIED_LIST));
        assert!(!CleanMask::GAME_LAUNCH_STANDARD.contains(CleanMask::STANDBY_LIST));

        assert_eq!(
            game_launch_mask_for_tier(1, true),
            (1, CleanMask::WORKING_SET)
        );
        assert_eq!(
            game_launch_mask_for_tier(2, true),
            (2, CleanMask::GAME_LAUNCH_STANDARD)
        );
        assert_eq!(
            game_launch_mask_for_tier(0, true),
            (2, CleanMask::GAME_LAUNCH_STANDARD)
        );
        assert_eq!(game_launch_mask_for_tier(3, true), (3, CleanMask::ALL));
        assert_eq!(
            game_launch_mask_for_tier(2, false),
            (1, CleanMask::WORKING_SET)
        );
        assert_eq!(
            game_launch_mask_for_tier(3, false),
            (1, CleanMask::WORKING_SET)
        );
    }

    #[test]
    fn nt_abi_struct_layouts_match_windows_headers() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<SystemFileCacheInformation>(), 64);
            assert_eq!(offset_of!(SystemFileCacheInformation, page_fault_count), 16);
            assert_eq!(
                offset_of!(SystemFileCacheInformation, minimum_working_set),
                24
            );
            assert_eq!(
                offset_of!(SystemFileCacheInformation, maximum_working_set),
                32
            );
            assert_eq!(offset_of!(SystemFileCacheInformation, flags), 60);

            assert_eq!(size_of::<MemoryCombineInformationEx>(), 24);
            assert_eq!(offset_of!(MemoryCombineInformationEx, pages_combined), 8);
            assert_eq!(offset_of!(MemoryCombineInformationEx, flags), 16);
        }
        #[cfg(target_pointer_width = "32")]
        {
            assert_eq!(size_of::<SystemFileCacheInformation>(), 36);
            assert_eq!(
                offset_of!(SystemFileCacheInformation, minimum_working_set),
                12
            );
            assert_eq!(
                offset_of!(SystemFileCacheInformation, maximum_working_set),
                16
            );
            assert_eq!(size_of::<MemoryCombineInformationEx>(), 12);
        }
    }

    #[test]
    fn optional_nt_status_classification_preserves_real_errors() {
        assert!(is_info_class_fallback_status(STATUS_INVALID_INFO_CLASS));
        assert!(is_info_class_fallback_status(STATUS_NOT_IMPLEMENTED));
        assert!(!is_info_class_fallback_status(STATUS_NOT_SUPPORTED));

        assert!(is_optional_nt_unsupported(STATUS_INVALID_INFO_CLASS, false));
        assert!(is_optional_nt_unsupported(STATUS_NOT_IMPLEMENTED, false));
        assert!(is_optional_nt_unsupported(STATUS_NOT_SUPPORTED, false));
        assert!(!is_optional_nt_unsupported(STATUS_UNSUCCESSFUL, false));
        assert!(is_optional_nt_unsupported(STATUS_UNSUCCESSFUL, true));

        let access_denied = 0xC000_0022u32 as i32;
        let priv_not_held = 0xC000_0061u32 as i32;
        assert!(!is_optional_nt_unsupported(access_denied, true));
        assert!(!is_optional_nt_unsupported(priv_not_held, true));
    }

    #[test]
    fn volume_device_path_strips_trailing_slash_only_for_volume_guids() {
        let valid = wide(r"\\?\Volume{11111111-2222-3333-4444-555555555555}\");
        let parsed = volume_device_path(&valid).expect("valid volume GUID path");
        assert_eq!(
            parsed,
            wide(r"\\?\Volume{11111111-2222-3333-4444-555555555555}")
        );
        assert!(volume_device_path(&wide(r"C:\")).is_none());
        assert!(volume_device_path(&wide(r"\\?\Volume{1111}")).is_none());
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
        assert_eq!(
            format_trim_osd_subtitle(&empty),
            "已清理 0 B · 已用 0 B（0%）"
        );
        empty.after_avail_mib = 1023.0;
        assert_eq!(
            format_trim_osd_subtitle(&empty),
            "已清理 0 B · 已用 1 MB（<1%）"
        );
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
            let invalid = MemoryTrimReport {
                after_total_mib: Some(total),
                ..report.clone()
            };
            assert_eq!(
                format_trim_osd_subtitle(&invalid),
                "已清理 1 MB · 已用内存未知"
            );
        }
        let mut value = serde_json::to_value(&report).unwrap();
        let obj = value.as_object_mut().unwrap();
        obj.remove("after_total_mib");
        obj.remove("executed_regions_mask");
        obj.remove("flushed_volumes");
        obj.remove("pages_combined");
        let old: MemoryTrimReport = serde_json::from_value(value).unwrap();
        assert_eq!(old.after_total_mib, None);
        assert_eq!(old.executed_regions_mask, 0);
        assert_eq!(old.flushed_volumes, 0);
        assert_eq!(old.pages_combined, 0);
        assert_eq!(format_trim_osd_subtitle(&old), "清理量和已用内存未知");
    }
}
