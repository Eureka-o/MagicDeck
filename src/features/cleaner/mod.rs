//! Declarative Dism++-grade Windows disk cleanup engine implementing:
//! - Dynamic environment, User Shell Folders, fixed drive, and Steam VDF discovery
//! - ReparsePoint (0x400) traversal stop & dir-recreate protection
//! - NTFS hardlink (nNumberOfLinks > 1) real-reclaimable byte deduplication
//! - 10-minute recent-write safety guard & *.lock/.staging skipping
//! - Protected exclusion redlines (Cookies, Login Data, IM DBs, NGX, Package Cache, WinSxS)
//! - Snapshot-bound file operations and explicit Windows Shell recycling
use crate::native::{
    fs_safe::{self, FileStamp},
    registry,
    sys_util::{wide, Handle},
};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
    ffi::{c_char, c_int, c_void, CString},
    fs,
    io::Read,
    mem::size_of,
    os::windows::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Instant, SystemTime},
};
use windows::Win32::Globalization::{MultiByteToWideChar, CP_ACP, CP_OEMCP, MB_ERR_INVALID_CHARS};
use windows_sys::{
    w,
    Win32::{
        Foundation::{CloseHandle, FreeLibrary, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, FILE_ATTRIBUTE_REPARSE_POINT,
        },
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                TH32CS_SNAPPROCESS,
            },
            LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
        },
    },
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DRIVE_FIXED: u32 = 3;
const MIN_AGE_SECS: u64 = 600; // 10-minute active-file guard

static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);
static ACTIVE_WRITES: AtomicUsize = AtomicUsize::new(0);

pub fn request_cancel() {
    CANCEL_REQUESTED.store(true, Ordering::SeqCst);
}

pub fn clear_cancel() {
    CANCEL_REQUESTED.store(false, Ordering::SeqCst);
}

pub fn is_cancel_requested() -> bool {
    CANCEL_REQUESTED.load(Ordering::Acquire)
}

pub fn has_active_write() -> bool {
    ACTIVE_WRITES.load(Ordering::Acquire) > 0
}

pub fn wait_for_active_writes(timeout: std::time::Duration) {
    let deadline = Instant::now() + timeout;
    while has_active_write() && Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

struct ActiveWriteGuard;
impl ActiveWriteGuard {
    fn enter() -> Self {
        ACTIVE_WRITES.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for ActiveWriteGuard {
    fn drop(&mut self) {
        ACTIVE_WRITES.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanItemReport {
    pub id: String,
    pub category: String,
    pub title: String,
    pub risk_tier: String,
    pub requires_admin: bool,
    pub reclaimable_bytes: u64,
    pub hardlink_skipped_bytes: u64,
    pub file_count: u64,
    pub locked_by: Option<String>,
    pub side_effect_note: String,
    pub checked_by_default: bool,
    pub action_hint: String,
    pub sample_paths: Vec<String>,
    #[serde(default)]
    pub status_text: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub scanned: bool,
    #[serde(default)]
    pub repair_suggested: bool,
    // A serialized report is informational only. Only a live scan can authorize an operation.
    #[serde(skip)]
    target: Option<Arc<ScannedRuleTargets>>,
}

impl CleanItemReport {
    pub fn actionable(&self, elevated: bool) -> bool {
        self.scanned && self.target.is_some() && (!self.requires_admin || elevated)
    }

    pub fn invalidate(&mut self, status: &str) {
        self.target = None;
        if self.id == "win_winsxs" {
            self.side_effect_note = "通过 DISM 分析组件存储，检查是否需要清理或修复。".into();
        }
        self.scanned = false;
        self.reclaimable_bytes = 0;
        self.hardlink_skipped_bytes = 0;
        self.file_count = 0;
        self.sample_paths.clear();
        self.locked_by = None;
        self.repair_suggested = false;
        self.status_text = status.into();
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpaceHogEntry {
    pub path: String,
    pub name: String,
    pub bytes: u64,
    pub share_pct: f32,
    #[serde(skip)]
    stamp: Option<FileStamp>,
}

impl SpaceHogEntry {
    pub fn can_recycle(&self) -> bool {
        self.stamp.is_some() && !protected_space_path(Path::new(&self.path))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemFootprint {
    pub target_root: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub recycle_bin_bytes: u64,
    pub hiberfil_bytes: u64,
    pub pagefile_bytes: u64,
    pub compact_os_enabled: Option<bool>,
    pub compact_os_note: String,
    pub winsxs_corrupt: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiskSpaceAnalysisReport {
    pub target_root: String,
    pub scanned_bytes: u64,
    pub scanned_files: u64,
    pub scan_ms: u64,
    pub footprint: SystemFootprint,
    pub top_dirs: Vec<SpaceHogEntry>,
    pub top_files: Vec<SpaceHogEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecycleBinReport {
    pub total_bytes: u64,
    pub total_items: u64,
    pub per_drive: Vec<String>,
    #[serde(skip)]
    drives: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiskCleanScanReport {
    pub items: Vec<CleanItemReport>,
    pub recycle_bin: RecycleBinReport,
    pub system_drive_free_bytes: u64,
    pub scan_ms: u64,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiskCleanExecuteCmd {
    /// `"clean_selected"` | `"empty_recycle_bin"` | `"dism_analyze"` | `"dism_cleanup"`
    pub op: String,
    #[serde(skip)]
    targets: Vec<Arc<ScannedRuleTargets>>,
    #[serde(default)]
    pub drive_root: Option<String>,
    #[serde(default = "default_true")]
    pub use_recycle_bin: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiskCleanExecuteResult {
    pub message: String,
    pub recycled_bytes: u64,
    pub deleted_files: u64,
    pub skipped_locked: u64,
    pub free_bytes_before: u64,
    pub free_bytes_after: u64,
    pub recycle_bin: RecycleBinReport,
    pub dism_recommended: Option<bool>,
    #[serde(default)]
    pub outcomes: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
enum CleanStrategy {
    RecyclePaths { recreate_dirs: Vec<PathBuf> },
    DismComponentCleanup { recommended: bool },
    DeletePnpDrivers { oem_infs: Vec<String> },
    SqliteVacuum,
    EmptyRecycleBin { preview: RecycleBinReport },
}

#[derive(Debug, Clone)]
struct ScannedRuleTargets {
    id: String,
    title: String,
    requires_admin: bool,
    files: Vec<ScannedFile>,
    strategy: CleanStrategy,
}

impl DiskCleanExecuteCmd {
    pub fn selected(items: &[&CleanItemReport], use_recycle_bin: bool) -> Self {
        Self {
            op: "clean_selected".into(),
            targets: items
                .iter()
                .filter_map(|item| item.target.clone())
                .collect(),
            drive_root: None,
            use_recycle_bin,
        }
    }

    pub fn restore_health() -> Self {
        Self {
            op: "dism_restore_health".into(),
            targets: Vec::new(),
            drive_root: None,
            use_recycle_bin: true,
        }
    }
}

mod catalog;
mod execute;
mod policy;
mod scan;
mod space;
mod system_ops;
mod winsxs;

#[cfg(test)]
mod tests;

use catalog::*;
#[cfg(test)]
use execute::*;
use policy::*;
use space::*;
use system_ops::*;
use winsxs::*;

pub use catalog::{
    preset_catalog_skeleton, scan_disk_cleanup, scan_disk_cleanup_with_progress, scan_recycle_bin,
};
pub use execute::{execute_disk_cleanup, execute_disk_cleanup_with_progress};
pub use policy::{
    compare_version_parts, dedup_numeric_plugin_dirs, dedup_semver_files, dedup_wps_addon_dirs,
    is_excluded_path, is_recent_file, parse_semver_like, query_drive_spaces, DriveSpaceInfo,
};
pub use scan::scan_selected_disk_cleanup_with_progress;
pub use space::{
    analyze_disk_space_with_progress, query_system_footprint, recycle_analyzed_file,
    reveal_in_explorer, space_analysis_targets,
};
pub use winsxs::{parse_dism_analyze_report, parse_dism_recommend_cleanup, DismAnalyzeInfo};

pub(crate) use execute::execute_prepared;
pub(crate) use scan::scan_selected_prepared;
pub(crate) use space::analyze_space_prepared;
