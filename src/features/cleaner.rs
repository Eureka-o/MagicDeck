//! Declarative Dism++-grade Windows disk cleanup engine implementing:
//! - Dynamic environment, User Shell Folders, fixed drive, and Steam VDF discovery
//! - ReparsePoint (0x400) traversal stop & dir-recreate protection
//! - NTFS hardlink (nNumberOfLinks > 1) real-reclaimable byte deduplication
//! - 10-minute recent-write safety guard & *.lock/.staging skipping
//! - Protected exclusion redlines (Cookies, Login Data, IM DBs, NGX, Package Cache, WinSxS)
//! - Snapshot-bound file operations and explicit Windows Shell recycling
use crate::native::{
    fs_safe, registry,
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

pub fn is_excluded_path(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    if lower.contains("\\system32\\driverstore\\temp\\") || lower.ends_with("\\system32\\driverstore\\temp") {
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        if !matches!(ext.as_str(), "sys" | "dll" | "exe" | "inf" | "cat") {
            return false;
        }
    }
    const PROTECTED_FRAGMENTS: &[&str] = &[
        "\\package cache",
        "\\nvidia\\ngx",
        "\\windowsapps",
        "\\system32\\",
        "\\winsxs\\",
        "\\softwaredistribution\\datastore",
        "\\steamapps\\common",
        "\\steam\\userdata",
        "\\.codex\\sessions",
        "\\.codex\\archived_sessions",
        "\\.gemini\\tmp\\",
        "\\.ssh\\",
        "\\.aws\\",
        "\\.gnupg\\",
        "\\user\\workspacestorage\\",
        "\\tencent\\nt_qq",
        "\\xwechat_files",
        "\\wechat files",
        "\\cookies",
        "\\login data",
        "\\web data",
        "\\local storage",
        "\\session storage",
        "\\indexeddb",
        "\\extensions\\",
        "\\.git\\",
        "\\node_modules\\",
    ];
    if PROTECTED_FRAGMENTS.iter().any(|f| lower.contains(f)) {
        return true;
    }
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
        let nl = name.to_ascii_lowercase();
        if matches!(
            nl.as_str(),
            "network"
                | "cookies"
                | "local storage"
                | "session storage"
                | "indexeddb"
                | "databases"
                | "preferences"
                | "login data"
                | "web data"
                | "extensions"
                | ".staging"
                | "datastore"
        ) || nl.ends_with(".lock")
        {
            return true;
        }
    }
    false
}

pub fn is_recent_file(modified: Option<SystemTime>, now: SystemTime, min_age_secs: u64) -> bool {
    if min_age_secs == 0 {
        return false;
    }
    match modified.and_then(|m| now.duration_since(m).ok()) {
        Some(age) => age.as_secs() < min_age_secs,
        None => true,
    }
}

pub fn compare_version_parts(a: &[u64], b: &[u64]) -> std::cmp::Ordering {
    let len = a.len().max(b.len());
    for i in 0..len {
        let av = *a.get(i).unwrap_or(&0);
        let bv = *b.get(i).unwrap_or(&0);
        match av.cmp(&bv) {
            std::cmp::Ordering::Equal => continue,
            ord => return ord,
        }
    }
    std::cmp::Ordering::Equal
}

pub fn parse_semver_like(name: &str) -> Option<(Vec<u64>, bool)> {
    // Stable releases outrank prereleases (-alpha / -beta / -rc).
    let prerelease = name.contains("-alpha") || name.contains("-beta") || name.contains("-rc");
    let mut best: Vec<u64> = Vec::new();
    let mut current = Vec::new();
    for tok in name.split(|c: char| !c.is_ascii_digit() && c != '.') {
        let nums: Vec<u64> = tok
            .split('.')
            .filter(|p| !p.is_empty())
            .filter_map(|p| p.parse::<u64>().ok())
            .collect();
        if nums.len() >= 2 && nums.len() >= current.len() {
            current = nums;
        }
    }
    if !current.is_empty() {
        best = current;
    }
    if best.is_empty() {
        None
    } else {
        Some((best, prerelease))
    }
}

pub fn dedup_semver_files(files: &[(PathBuf, String, u64)]) -> Vec<PathBuf> {
    // Returns stale older files, strictly preserving the newest stable (or top) binary.
    let mut parsed: Vec<(Vec<u64>, bool, u64, &PathBuf)> = files
        .iter()
        .filter_map(|(p, name, mtime)| parse_semver_like(name).map(|(v, pre)| (v, pre, *mtime, p)))
        .collect();
    if parsed.len() <= 1 {
        return Vec::new();
    }
    parsed.sort_by(|a, b| {
        compare_version_parts(&b.0, &a.0)
            .then_with(|| a.1.cmp(&b.1)) // false (stable) before true (prerelease)
            .then_with(|| b.2.cmp(&a.2))
    });
    parsed.into_iter().skip(1).map(|x| x.3.clone()).collect()
}

pub fn dedup_wps_addon_dirs(dirs: &[(PathBuf, String)]) -> Vec<PathBuf> {
    let mut by_prefix: HashMap<String, Vec<(Vec<u64>, PathBuf)>> = HashMap::new();
    for (path, name) in dirs {
        if let Some((prefix, ver_str)) = name.rsplit_once('_') {
            let nums: Vec<u64> = ver_str
                .split('.')
                .filter_map(|s| s.parse::<u64>().ok())
                .collect();
            if !prefix.is_empty() && !nums.is_empty() {
                by_prefix
                    .entry(prefix.to_ascii_lowercase())
                    .or_default()
                    .push((nums, path.clone()));
            }
        }
    }
    let mut stale = Vec::new();
    for (_, mut list) in by_prefix {
        if list.len() <= 1 {
            continue;
        }
        list.sort_by(|a, b| compare_version_parts(&b.0, &a.0));
        for (_, p) in list.into_iter().skip(1) {
            stale.push(p);
        }
    }
    stale
}

/// Deduplicates pure-numeric version subdirectories (such as WeChat `xplugin\plugins\<Name>\<ver>`),
/// strictly preserving the newest non-empty version and never deleting empty placeholder dirs.
pub fn dedup_numeric_plugin_dirs(dirs: &[(PathBuf, String)]) -> Vec<PathBuf> {
    let mut non_empty: Vec<(u64, PathBuf)> = Vec::new();
    for (path, name) in dirs {
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(ver) = name.parse::<u64>() else {
            continue;
        };
        let has_file = fs::read_dir(path)
            .ok()
            .map(|mut rd| rd.any(|e| e.is_ok()))
            .unwrap_or(false);
        if has_file {
            non_empty.push((ver, path.clone()));
        }
    }
    if non_empty.len() <= 1 {
        return Vec::new();
    }
    non_empty.sort_by(|a, b| b.0.cmp(&a.0));
    non_empty.into_iter().skip(1).map(|x| x.1).collect()
}

fn decode_windows_bytes(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    for cp in [CP_OEMCP, CP_ACP] {
        if bytes.is_empty() {
            return String::new();
        }
        let needed = unsafe { MultiByteToWideChar(cp, MB_ERR_INVALID_CHARS, bytes, None) };
        if needed > 0 {
            let mut wbuf = vec![0u16; needed as usize];
            let written = unsafe {
                MultiByteToWideChar(cp, MB_ERR_INVALID_CHARS, bytes, Some(&mut wbuf))
            };
            if written > 0 {
                return String::from_utf16_lossy(&wbuf[..written as usize]);
            }
        }
    }
    String::from_utf8_lossy(bytes).to_string()
}

fn strip_verbatim_prefix(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p
    }
}

/// Resolves a whitelisted top-level junction/reparse directory (e.g. `%LOCALAPPDATA%\uv\cache`)
/// to its real physical path while keeping drive roots and protected paths off-limits.
fn resolve_safe_scan_root(path: &Path) -> Option<(PathBuf, bool)> {
    if !path.is_absolute() || !path.is_dir() || is_excluded_path(path) {
        return None;
    }
    // Resolve ancestor junctions too. A redirected cache must never expand to an entire drive.
    let resolved = strip_verbatim_prefix(fs::canonicalize(path).ok()?);
    if !is_local_subpath(&resolved) || is_excluded_path(&resolved) || protected_root(&resolved) {
        return None;
    }
    Some((resolved, is_reparse_point(path)))
}

fn protected_root(path: &Path) -> bool {
    // A redirected cache must not expand to a whole user profile or system directory.
    let leaf = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        leaf.as_str(),
        "users"
            | "windows"
            | "program files"
            | "program files (x86)"
            | "programdata"
            | "documents"
            | "desktop"
            | "downloads"
            | "pictures"
            | "videos"
            | "appdata"
            | "system32"
            | "winsxs"
            | ".codex"
            | ".gemini"
    ) {
        return true;
    }
    [
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "SystemRoot",
        "ProgramData",
    ]
    .iter()
    .filter_map(std::env::var_os)
    .any(|p| path.as_os_str().eq_ignore_ascii_case(&p))
}

fn is_local_subpath(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    path.is_absolute()
        && path.parent().is_some()
        && matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        && !path.components().any(|c| c == Component::ParentDir)
}

fn is_guid_temp_dirname(name: &str) -> bool {
    if !name.starts_with('.') || name.len() != 37 {
        return false;
    }
    let b = &name.as_bytes()[1..];
    b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, &c)| i == 8 || i == 13 || i == 18 || i == 23 || c.is_ascii_hexdigit())
}

fn is_reparse_point(path: &Path) -> bool {
    fs_safe::is_reparse_path(path)
}

use fs_safe::FileStamp;

#[derive(Debug, Clone)]
struct ScannedFile {
    path: PathBuf,
    stamp: FileStamp,
}

fn file_stamp(path: &Path) -> Option<(FileStamp, u32)> {
    let (_, stamp, links) = open_scanned_file(path, false)?;
    Some((stamp, links))
}

fn open_scanned_file(path: &Path, deleting: bool) -> Option<(Handle, FileStamp, u32)> {
    if !is_local_subpath(path) || is_excluded_path(path) {
        return None;
    }
    fs_safe::open_regular_file(path, deleting)
}

impl ScannedFile {
    fn unchanged(&self) -> bool {
        file_stamp(&self.path) == Some((self.stamp, 1))
    }

    fn delete_if_unchanged(&self) -> bool {
        if !is_local_subpath(&self.path) || is_excluded_path(&self.path) {
            return false;
        }
        fs_safe::delete_file_verified(&self.path, Some(self.stamp))
    }
}

#[derive(Default)]
struct WalkStats {
    reclaimable_bytes: u64,
    hardlink_skipped_bytes: u64,
    file_count: u64,
    sample_paths: Vec<String>,
    top_samples: BinaryHeap<Reverse<(u64, String)>>,
}

impl WalkStats {
    fn record_sample(&mut self, size: u64, path: &Path) {
        let entry = (size, path.to_string_lossy().to_string());
        if self.top_samples.len() < 8 {
            self.top_samples.push(Reverse(entry));
        } else if let Some(mut min_entry) = self.top_samples.peek_mut() {
            if size > min_entry.0 .0 {
                *min_entry = Reverse(entry);
            }
        }
    }

    fn merge(&mut self, other: WalkStats) {
        self.reclaimable_bytes = self.reclaimable_bytes.saturating_add(other.reclaimable_bytes);
        self.hardlink_skipped_bytes = self
            .hardlink_skipped_bytes
            .saturating_add(other.hardlink_skipped_bytes);
        self.file_count = self.file_count.saturating_add(other.file_count);
        for Reverse((sz, p)) in other.top_samples {
            self.record_sample(sz, Path::new(&p));
        }
        if self.sample_paths.len() < 6 {
            for sp in other.sample_paths {
                if self.sample_paths.len() >= 6 {
                    break;
                }
                self.sample_paths.push(sp);
            }
        }
    }

    fn finalize_samples(&mut self) {
        if !self.top_samples.is_empty() {
            let mut items: Vec<(u64, String)> =
                self.top_samples.drain().map(|Reverse(x)| x).collect();
            items.sort_by(|a, b| b.0.cmp(&a.0));
            self.sample_paths = items
                .into_iter()
                .take(8)
                .map(|(sz, p)| format!("[{}] {}", format_scan_size(sz), p))
                .collect();
        }
    }
}

fn collect_tree_stats(
    root: &Path,
    min_age_secs: u64,
    ext_filter: Option<&[&str]>,
    depth_limit: usize,
    out_paths: &mut Vec<PathBuf>,
) -> WalkStats {
    collect_tree_stats_impl(root, min_age_secs, ext_filter, depth_limit, false, out_paths)
}

fn collect_tree_stats_follow_root(
    root: &Path,
    min_age_secs: u64,
    ext_filter: Option<&[&str]>,
    depth_limit: usize,
    out_paths: &mut Vec<PathBuf>,
    recreate_dirs: &mut Vec<PathBuf>,
) -> WalkStats {
    let Some((resolved, was_junction)) = resolve_safe_scan_root(root) else {
        return WalkStats::default();
    };
    if !was_junction {
        recreate_dirs.push(resolved.clone());
    }
    collect_tree_stats_impl(&resolved, min_age_secs, ext_filter, depth_limit, true, out_paths)
}

fn collect_tree_stats_impl(
    root: &Path,
    min_age_secs: u64,
    ext_filter: Option<&[&str]>,
    depth_limit: usize,
    root_resolved: bool,
    out_paths: &mut Vec<PathBuf>,
) -> WalkStats {
    let mut stats = WalkStats::default();
    if !is_local_subpath(root)
        || (!root_resolved && is_reparse_point(root))
        || is_excluded_path(root)
    {
        return stats;
    }
    let now = SystemTime::now();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited_dirs = 0usize;
    let temp_root = root
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("Temp") || s.eq_ignore_ascii_case("tmp"));

    while let Some((dir, depth)) = stack.pop() {
        if visited_dirs >= 25_000 || is_reparse_point(&dir) || is_excluded_path(&dir) {
            continue;
        }
        if (temp_root || depth == 0) && (dir.join(".git").exists() || dir.join(".hg").exists()) {
            continue;
        }
        visited_dirs += 1;
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if is_excluded_path(&p) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                continue;
            }
            if meta.is_dir() {
                if depth < depth_limit {
                    stack.push((p, depth + 1));
                }
            } else if meta.is_file() {
                if let Some(exts) = ext_filter {
                    let ext = p
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|s| s.to_ascii_lowercase())
                        .unwrap_or_default();
                    if !exts.iter().any(|allowed| *allowed == ext) {
                        continue;
                    }
                }
                if is_recent_file(meta.modified().ok(), now, min_age_secs) {
                    continue;
                }
                let size = meta.file_size();
                stats.reclaimable_bytes = stats.reclaimable_bytes.saturating_add(size);
                stats.file_count += 1;
                stats.record_sample(size, &p);
                out_paths.push(p);
            }
        }
    }
    stats
}

fn collect_direct_children_stats(
    root: &Path,
    min_age_secs: u64,
    ext_filter: Option<&[&str]>,
) -> (WalkStats, Vec<PathBuf>) {
    let mut out_paths = Vec::new();
    let stats = collect_tree_stats(root, min_age_secs, ext_filter, 0, &mut out_paths);
    (stats, out_paths)
}

fn fixed_drive_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for idx in 0..26u32 {
        if (mask & (1 << idx)) == 0 {
            continue;
        }
        let letter = (b'A' + idx as u8) as char;
        let root_str = format!("{letter}:\\");
        if unsafe { GetDriveTypeW(wide(&root_str).as_ptr()) } == DRIVE_FIXED {
            roots.push(PathBuf::from(root_str));
        }
    }
    roots
}

fn drive_free_bytes(root: &Path) -> u64 {
    let mut avail = 0u64;
    let mut total = 0u64;
    let mut free = 0u64;
    unsafe {
        if GetDiskFreeSpaceExW(
            wide(&root.to_string_lossy()).as_ptr(),
            &raw mut avail,
            &raw mut total,
            &raw mut free,
        ) != 0
        {
            return avail;
        }
    }
    0
}

fn running_process_names() -> HashSet<String> {
    let mut set = HashSet::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return set;
        }
        let mut pe = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..std::mem::zeroed()
        };
        if Process32FirstW(snap, &raw mut pe) != 0 {
            loop {
                let end = pe
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(pe.szExeFile.len());
                let name = String::from_utf16_lossy(&pe.szExeFile[..end]).to_ascii_lowercase();
                if !name.is_empty() {
                    set.insert(name);
                }
                if Process32NextW(snap, &raw mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    set
}

fn find_running_blocker(running: &HashSet<String>, watch_procs: &[&str]) -> Option<String> {
    for p in watch_procs {
        if running.contains(&p.to_ascii_lowercase()) {
            return Some((*p).to_string());
        }
    }
    None
}

pub fn scan_recycle_bin() -> RecycleBinReport {
    use windows::{
        core::PCWSTR,
        Win32::UI::Shell::{SHQueryRecycleBinW, SHQUERYRBINFO},
    };

    let mut report = RecycleBinReport::default();
    for root in fixed_drive_roots() {
        let mut info = SHQUERYRBINFO {
            cbSize: size_of::<SHQUERYRBINFO>() as u32,
            ..Default::default()
        };
        let name = wide(&root.to_string_lossy());
        if unsafe { SHQueryRecycleBinW(PCWSTR(name.as_ptr()), &mut info) }.is_err() {
            continue;
        }
        let count = info.i64NumItems.max(0) as u64;
        let bytes = info.i64Size.max(0) as u64;
        if count > 0 || bytes > 0 {
            report.drives.push(root.to_string_lossy().to_string());
            report.total_items = report.total_items.saturating_add(count);
            report.total_bytes = report.total_bytes.saturating_add(bytes);
            report.per_drive.push(format!(
                "{} {count} 项 ({})",
                root.display(),
                format_scan_size(bytes)
            ));
        }
    }
    report
}

fn push_dism_rule(
    items: &mut Vec<CleanItemReport>,
    seen: &mut HashSet<FileStamp>,
    id: &str,
    category: &str,
    title: &str,
    description: &str,
    requires_admin: bool,
    locked_by: Option<String>,
    side_effect_note: &str,
    checked_by_default: bool,
    action_hint: &str,
    mut status_text: String,
    repair_suggested: bool,
    mut stats: WalkStats,
    paths: Vec<PathBuf>,
    strategy: CleanStrategy,
    on_rule_done: &mut impl FnMut(&CleanItemReport),
) {
    // Finalize totals and preview samples from exactly the files we can execute.
    let regular = matches!(strategy, CleanStrategy::RecyclePaths { .. });
    let mut files = Vec::with_capacity(paths.len());
    if regular {
        stats = WalkStats::default();
    }
    for path in paths {
        let Some((stamp, links)) = file_stamp(&path) else {
            continue;
        };
        if links != 1 {
            stats.hardlink_skipped_bytes = stats.hardlink_skipped_bytes.saturating_add(stamp.size);
            continue;
        }
        if stamp.index != 0 && !seen.insert(stamp) {
            continue;
        }
        if regular {
            stats.file_count += 1;
            stats.reclaimable_bytes = stats.reclaimable_bytes.saturating_add(stamp.size);
            stats.record_sample(stamp.size, &path);
        }
        files.push(ScannedFile { path, stamp });
    }
    if regular && (stats.file_count > 0 || status_text.ends_with('B')) {
        status_text = format_scan_size(stats.reclaimable_bytes);
    }
    stats.finalize_samples();
    let can_run = match &strategy {
        CleanStrategy::DismComponentCleanup { recommended } => *recommended && !repair_suggested,
        CleanStrategy::EmptyRecycleBin { .. } => {
            stats.file_count > 0 || stats.reclaimable_bytes > 0
        }
        CleanStrategy::DeletePnpDrivers { oem_infs } => !oem_infs.is_empty(),
        CleanStrategy::SqliteVacuum | CleanStrategy::RecyclePaths { .. } => !files.is_empty(),
    };
    let target = can_run.then(|| {
        Arc::new(ScannedRuleTargets {
            id: id.to_string(),
            title: title.to_string(),
            requires_admin,
            files,
            strategy,
        })
    });
    let report = CleanItemReport {
        id: id.to_string(),
        category: category.to_string(),
        title: title.to_string(),
        risk_tier: String::new(),
        requires_admin,
        reclaimable_bytes: stats.reclaimable_bytes,
        hardlink_skipped_bytes: stats.hardlink_skipped_bytes,
        file_count: stats.file_count,
        locked_by,
        side_effect_note: side_effect_note.to_string(),
        checked_by_default: CATALOG_SPECS
            .iter()
            .find(|s| s.0 == id)
            .map_or(checked_by_default, |s| s.5),
        action_hint: action_hint.to_string(),
        sample_paths: stats.sample_paths,
        status_text,
        description: description.to_string(),
        scanned: true,
        target,
        repair_suggested,
    };
    on_rule_done(&report);
    items.push(report);
}

fn format_scan_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

type RuleSpec = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    bool,
    bool,
);

const EXTRA_CACHE_SPECS: &[RuleSpec] = &[
    ("firefox_cache", "浏览器与应用", "Firefox 网页缓存", "扫描本地 Firefox 各配置中的 cache2 目录。", "保留书签、密码、历史与离线站点数据。", true, false),
    ("thunderbird_cache", "浏览器与应用", "Thunderbird 网页缓存", "扫描本地邮件客户端的网页资源缓存。", "仅处理 cache2，保留邮箱、附件和账户配置。", true, false),
    ("opera_cache", "浏览器与应用", "Opera 与 Opera GX", "扫描稳定版及 GX 的网页、代码和图形缓存。", "保留站点数据与浏览器配置。", true, false),
    ("chat_cache", "浏览器与应用", "Discord、Slack 与 Teams", "扫描桌面客户端的静态资源、代码和图形缓存。", "保留聊天库、下载、登录态与本地存储。", true, false),
    ("epic_cache", "浏览器与应用", "Epic 启动器网页缓存", "扫描启动器 webcache 中的网页、代码和图形缓存。", "保留游戏文件、存档和安装清单。", false, false),
    ("browser_crash", "浏览器与应用", "浏览器崩溃报告", "扫描 Chrome、Edge 和 Brave 一周前的 Crashpad 转储。", "仅处理 .dmp 文件，排查浏览器崩溃时请保留。", false, false),
    ("dev_cargo", "开发工具", "Rust Cargo 下载归档", "扫描本地 registry/cache 下超过 30 天的 .crate 压缩包。", "保留源码、索引和工具。离线构建可能需要这些归档。", false, false),
    ("dev_gradle", "开发工具", "Gradle 构建缓存", "扫描 build-cache-1 下超过 30 天的哈希命名构建产物。", "保留依赖仓库、包装器和锁文件，首次构建可能变慢。", false, false),
    ("quark_cache", "浏览器与应用", "夸克浏览器", "扫描各浏览器配置中的网页、脚本、图形及扩展下载缓存。", "保留网盘文件、书签、账号与扩展本体。", true, false),
    ("notion_cache", "桌面软件", "Notion 桌面端", "清理 Notion 的网页、脚本与图形缓存。", "保留工作区数据库、登录信息和离线站点数据。", true, false),
    ("ai_desktop", "桌面软件", "Codex、Claude 与 AI 客户端", "清理 Codex、Claude、Cherry Studio、DeepSeek 的渲染缓存。", "不清理会话、知识库、模型、MCP 配置或运行环境。", true, false),
    ("editor_web", "开发工具", "编辑器渲染缓存", "清理 VS Code、Cursor、Antigravity、Windsurf 等的网页与图形缓存。", "保留所有插件、工作区、未保存文件备份和会话数据。", true, false),
    ("cloud_web", "桌面软件", "网盘客户端渲染缓存", "清理百度网盘、夸克网盘桌面端的代码和图形缓存。", "不清理同步目录、离线文件、上传或下载任务。", true, false),
    ("qq_web", "桌面软件", "QQ 桌面端网页缓存", "处理新版 QQ 桌面外壳的 Cache、Code Cache 与 GPUCache。", "保留聊天数据库、图片、视频和接收文件。", true, false),
    ("ding_web", "桌面软件", "钉钉网页与图形缓存", "扫描钉钉不同版本的网页缓存及渲染缓存。", "不会清理聊天附件、文档和会议录制。", true, false),
    ("desktop_logs", "桌面软件", "客户端历史日志", "清理钉钉、QQ、Cherry Studio、夸克网盘等一周前的日志。", "只处理日志目录中的 .log、.old 和 .etl 文件。", false, false),
    ("desktop_crash", "桌面软件", "应用崩溃转储", "清理常用桌面应用 Crashpad 下超过 7 天的 .dmp 文件。", "如需向开发者反馈崩溃问题，请保留转储。", false, false),
    ("win_web_cache", "系统相关", "Windows Internet 临时缓存", "清理当前用户 INetCache 下的 IE 静态资源。", "保留 Office 附件临时目录、浏览历史和 Cookie。", true, false),
    ("store_web_cache", "系统相关", "商店应用 WebView2 缓存", "清理应用包中 WebView2 默认配置的网页与图形缓存。", "保留应用数据、用户设置和登录态。", true, false),
    ("dev_pnpm_meta", "开发工具", "pnpm 元数据缓存", "清理 pnpm-cache 各版本超过 7 天的包元数据。", "不删除 pnpm 命令、工具、项目依赖或内容寻址存储。", false, false),
    ("dev_electron_builder", "开发工具", "Electron Builder 下载缓存", "清理 electron-builder 缓存中超过 30 天的压缩安装资源。", "下次打包可能重新下载工具。", false, false),
    ("dev_conda", "开发工具", "Conda 下载归档", "仅清理常见 Conda 包缓存顶层超过 30 天的 .conda 与 .tar.bz2 归档。", "保留环境、已解压包、索引和配置。离线安装可能受影响。", false, false),
    ("nvidia_compute", "游戏与创作", "NVIDIA CUDA 与 OptiX 缓存", "清理 CUDA ComputeCache 及 OptixCache 中一周前的编译结果。", "下次运行计算或渲染任务可能重新编译。", false, false),
    ("unreal_ddc", "游戏与创作", "Unreal Engine 本地衍生数据", "仅处理公共 DerivedDataCache 中超过 30 天的 .udd 文件。", "重建耗时可能较长。保留引擎、工程和素材。", false, false),
    ("adobe_media", "游戏与创作", "Adobe 媒体缓存", "清理超过 30 天的音频符合文件和波形缓存（.cfa、.pek）。", "保留项目、原始媒体和自动保存。再次打开项目时会重建。", false, false),
    ("ea_web", "游戏与创作", "EA 客户端缓存", "清理 EA 桌面启动器中的 QML 和网页渲染缓存。", "保留游戏安装文件、存档与配置。", true, false),
];

const CATALOG_SPECS: &[RuleSpec] = &[
    // (id, category, title, description, side_effect, default_checked, requires_admin)
    ("win_winsxs", "系统维护", "被取代的 WinSxS 组件", "分析并清理 Windows 更新后被新版本取代的历史系统组件与旧驱动备份。", "需管理员权限。使用 DISM 维护已被替代的组件，不重置更新基线。", false, true),
    ("win_old_drivers", "过期文件", "旧版驱动安装包缓存", "清理 NVIDIA 下载器与系统 DriverStore\\Temp 中的旧安装缓存。", "不影响当前已安装驱动正常运行。", true, true),
    ("app_old_addons", "过期文件", "办公、编辑器与插件旧版本", "清理 WPS 插件池旧版、微信 xplugin 冗余旧版、编辑器升级 .old 备份及旧版扩展。", "严格保留最新版本插件与扩展，不动文档、聊天库与配置。", true, false),
    ("app_updaters", "过期文件", "应用更新器重复安装包", "清理 LocalAppData 中已过期或重复的本地 *-updater 更新包、prepared.msix 与 Wix 工具缓存。", "仅保留新于或等于本地版本的组件，已安装程序正常使用。", true, false),
    ("oem_leftovers", "过期文件", "已停用品牌管家残留", "清理 ProgramData\\HONOR / Huawei 中品牌管家停止服务后的日志、崩溃转储与缓存。", "若官方电脑管家仍在运行将提示跳过活跃占用文件。", false, true),
    ("win_wer", "系统相关", "Windows 报告", "清理 Windows 错误报告归档（WER ReportArchive / ReportQueue / Temp）。", "不影响系统崩溃排查与运行。", true, true),
    ("win_cbs_logs", "系统相关", "Windows 事件与安装日志", "清理系统安装、CBS、DISM、Panther 及更新服务的历史归档日志。", "自动跳过当前被占用的活动日志文件。", true, true),
    ("win_dumps", "系统相关", "系统错误转储与内存快照", "清理系统蓝屏 Minidump、MEMORY.DMP 及用户程序 CrashDumps。", "历史报错分析完成后可安全释放。", true, true),
    ("win_update_dl", "系统维护", "Windows 下载缓存", "清理 SoftwareDistribution\\Download 中已下载的更新安装包。", "保留更新索引。更新服务正在运行或状态未知时跳过。", false, true),
    ("win_delivery_opt", "系统相关", "传递优化缓存", "清理 Windows 更新传递优化 P2P 下载缓存文件。", "后续如需重新下载系统更新将按需获取。", true, true),
    ("win_retail_demo", "系统相关", "零售演示离线内容", "清理系统中未使用的 RetailDemo 离线演示媒体缓存。", "仅对普通用户电脑无影响。", true, true),
    ("dev_toolchains", "开发工具", "NuGet / 开发包管理缓存", "跨联接清理 NuGet、pip、npm、pnpm、uv、Go build 与 Electron 下载缓存。", "保留软链外层与 uv/tools、npm/node_modules 等已安装 CLI；清理后重建项目将按需拉取。", false, false),
    ("win_thumb_cache", "缓存文件", "系统缩略图与图标缓存", "清理资源管理器缩略图与图标本地缓存数据库。", "清理后打开图片目录将按需自动重建缩略图。", true, false),
    ("chromium_webcache", "缓存文件", "浏览器与 WebView2 缓存", "跨联接清理 Edge、Chrome、Chromium 与 Electron / WebView2 静态资源缓存。", "严格排除账号密码、Cookie、登录态、书签与本地存储。", true, false),
    ("wechat_qq_caches", "缓存文件", "微信与 QQ 可再生缓存", "跨联接清理微信 4.x 日志与内嵌网页安全缓存、QQNT STemp 与腾讯会议日志。", "绝不触碰微信聊天记录、联系人数据库、Local Storage 与登录凭证。", true, false),
    ("ide_app_caches", "缓存文件", "编辑器与 AI 工具应用缓存", "清理 VS Code、Cursor、Antigravity、Windsurf、Codex 及 Gemini 客户端可再生缓存与日志。", "绝不触碰 AI 会话历史、用户代码与工作区配置。", true, false),
    ("wps_adobe_caches", "缓存文件", "WPS 与 Adobe 可再生缓存", "清理 WPS Office 缓存日志、Adobe 遥测与安装临时目录。", "严格排除 WPS Cloud Files 与用户个人文档目录。", true, false),
    ("steam_caches", "游戏与创作", "Steam 下载与网页缓存", "清理 Steam 更新残留包、日志、appcache 与内置浏览器缓存。", "严格保留 steamapps\\common 游戏本体及 userdata 存档。", false, false),
    ("gpu_shaders", "游戏与创作", "DirectX / NVIDIA / AMD / Intel 着色器缓存", "清理显卡驱动与系统 DirectX 编译的图形着色器缓存。", "默认不勾选；清理后首次进入游戏可能会重新编译着色器。", false, false),
    ("win_user_temp", "临时文件", "用户临时文件", "清理当前用户临时目录 (%TEMP%) 中的过期安装与解包残留。", "自动保护近 10 分钟内正在使用的热文件。", true, false),
    ("win_sys_temp", "临时文件", "系统临时文件", "清理 Windows 系统临时目录 (%SystemRoot%\\Temp) 过期文件。", "自动跳过运行中锁定的系统临时文件。", true, true),
    ("win_uwp_temp", "临时文件", "UWP 应用临时状态目录", "清理已安装微软商店应用 Packages\\*\\TempState 与 AC\\Temp 临时缓存。", "不影响任何应用账号数据与本地存档。", true, false),
    ("win_recycle_bin", "临时文件", "回收站", "清空所有本地固定磁盘中的 Windows 回收站文件。", "默认不勾选；选中后点击清理将直接彻底删除回收站内容。", false, false),
    ("win_old_pnp_drivers", "深度优化与驱动", "冗余第三方驱动包 (DriverStore)", "利用 pnputil 识别旧版本且未被任何设备使用的多余 OEM 驱动包。", "绝不使用 /force，现役及曾连接设备所用驱动均受系统保护跳过。", false, true),
    ("app_sqlite_vacuum", "深度优化与驱动", "数据库空洞整理 (SQLite VACUUM)", "使用系统内置 winsqlite3 压缩 Edge/Chrome 历史库与编辑器 state.vscdb 碎片空洞。", "无损紧缩数据库不删记录；若应用运行中出现锁定将自动跳过。", false, false),
    ("win_windows_old", "深度优化与驱动", "Windows.old 旧系统备份", "检测系统盘根目录中系统大版本升级遗留的 Windows.old 目录。", "清理后将无法通过系统设置回滚到上一个 Windows 版本。", false, true),
];

/// Returns the initial checklist immediately on opening Disk Cleanup,
/// displaying `"未扫描"` until the user selects items and runs a scan.
pub fn preset_catalog_skeleton() -> DiskCleanScanReport {
    let sys_drive = std::env::var_os("SystemDrive")
        .map(|s| PathBuf::from(format!("{}\\", s.to_string_lossy().trim_end_matches('\\'))))
        .unwrap_or_else(|| PathBuf::from(r"C:\"));
    let items = CATALOG_SPECS
        .iter()
        .chain(EXTRA_CACHE_SPECS)
        .map(
            |(id, cat, title, desc, note, def_on, req_admin)| CleanItemReport {
                id: (*id).to_string(),
                category: (*cat).to_string(),
                title: (*title).to_string(),
                risk_tier: String::new(),
                requires_admin: *req_admin,
                reclaimable_bytes: 0,
                hardlink_skipped_bytes: 0,
                file_count: 0,
                locked_by: None,
                side_effect_note: (*note).to_string(),
                checked_by_default: *def_on,
                action_hint: (*desc).to_string(),
                sample_paths: Vec::new(),
                status_text: "未扫描".to_string(),
                description: (*desc).to_string(),
                scanned: false,
                target: None,
                repair_suggested: false,
            },
        )
        .collect();
    DiskCleanScanReport {
        items,
        recycle_bin: RecycleBinReport::default(),
        system_drive_free_bytes: drive_free_bytes(&sys_drive),
        scan_ms: 0,
    }
}

pub fn scan_disk_cleanup(is_elevated: bool) -> DiskCleanScanReport {
    scan_disk_cleanup_with_progress(is_elevated, |_, _| {})
}

pub fn scan_disk_cleanup_with_progress(
    is_elevated: bool,
    on_progress: impl FnMut(u8, &str),
) -> DiskCleanScanReport {
    let all_ids: Vec<String> = CATALOG_SPECS
        .iter()
        .chain(EXTRA_CACHE_SPECS)
        .map(|s| s.0.to_string())
        .collect();
    scan_selected_disk_cleanup_with_progress(is_elevated, &all_ids, on_progress, |_| {})
}

fn profile_dirs(root: &Path, accept: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    if !is_local_subpath(root) || is_reparse_point(root) {
        return Vec::new();
    }
    fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| accept(&e.file_name().to_string_lossy()))
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && !is_reparse_point(&e.path()))
        .map(|e| e.path())
        .collect()
}

fn chromium_profiles(root: &Path) -> Vec<PathBuf> {
    let mut profiles = vec![root.to_path_buf(), root.join("Default")];
    profiles.extend(profile_dirs(root, |s| {
        s.strip_prefix("Profile ")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
    }));
    profiles
}

fn cache_roots(id: &str, local: &Path, roaming: &Path, home: &Path) -> Vec<PathBuf> {
    let mut bases = Vec::new();
    match id {
        "firefox_cache" | "thunderbird_cache" => {
            let root = if id == "firefox_cache" {
                r"Mozilla\Firefox\Profiles"
            } else {
                r"Thunderbird\Profiles"
            };
            return profile_dirs(&local.join(root), |_| true)
                .into_iter()
                .map(|p| p.join("cache2"))
                .collect();
        }
        "opera_cache" => {
            for dir in [
                r"Opera Software\Opera Stable",
                r"Opera Software\Opera GX Stable",
            ] {
                for parent in [local, roaming] {
                    bases.extend(chromium_profiles(&parent.join(dir)));
                }
            }
        }
        "chat_cache" => {
            bases.extend(
                [
                    "discord",
                    "discordcanary",
                    "discordptb",
                    "Slack",
                    r"Microsoft\Teams",
                ]
                .map(|p| roaming.join(p)),
            );
            bases.push(local.join(
                r"Packages\MSTeams_8wekyb3d8bbwe\LocalCache\Microsoft\MSTeams\EBWebView\Default",
            ));
        }
        "quark_cache" => bases.extend(chromium_profiles(&local.join(r"Quark\User Data"))),
        "notion_cache" => bases.push(roaming.join("Notion")),
        "ai_desktop" => {
            bases.extend(
                ["Codex", "Claude", "CherryStudio", "deepseek"].map(|app| roaming.join(app)),
            );
            bases.push(local.join(r"Packages\OpenAI.Codex_2p2nqsd0c76g0\LocalCache\Roaming\Codex"));
        }
        "editor_web" => bases.extend(
            [
                "Code",
                "Code - Insiders",
                "Cursor",
                "Antigravity",
                "Windsurf",
                "VSCodium",
            ]
            .map(|app| roaming.join(app)),
        ),
        "cloud_web" => {
            bases.extend(["BaiduNetdisk", "quark-cloud-drive"].map(|app| roaming.join(app)))
        }
        "qq_web" => bases.push(roaming.join("QQ")),
        "ding_web" => {
            for root in profile_dirs(local, |s| {
                s == "DingTalk"
                    || s.strip_prefix("DingTalk_")
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
            }) {
                bases.extend(chromium_profiles(&root));
            }
        }
        "desktop_logs" => {
            return [
                r"DingTalk\log",
                r"DingTalk\holmeslogs",
                r"DingTalk\updaterlogs",
                r"QQ\log",
                r"CherryStudio\logs",
                r"quark-cloud-drive\logs",
                r"Notion\logs",
            ]
            .map(|p| roaming.join(p))
            .to_vec()
        }
        "desktop_crash" => {
            return [
                "Codex",
                "Claude",
                "QQ",
                "CherryStudio",
                "Notion",
                "BaiduNetdisk",
                "Discord",
                "Slack",
            ]
            .map(|p| roaming.join(p).join(r"Crashpad\reports"))
            .to_vec()
        }
        "win_web_cache" => return vec![local.join(r"Microsoft\Windows\INetCache\IE")],
        "store_web_cache" => {
            for package in profile_dirs(&local.join("Packages"), |_| true) {
                for sub in [
                    r"LocalCache\Local\EBWebView\Default",
                    r"LocalState\EBWebView\Default",
                ] {
                    let base = package.join(sub);
                    if base.is_dir() && !is_reparse_point(&base) {
                        bases.push(base);
                    }
                }
            }
        }
        "dev_pnpm_meta" => {
            return profile_dirs(&local.join("pnpm-cache"), |s| {
                s.strip_prefix('v')
                    .is_some_and(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()))
            })
            .into_iter()
            .flat_map(|v| [v.join("metadata"), v.join("metadata-full")])
            .collect();
        }
        "dev_electron_builder" => return vec![local.join(r"electron-builder\Cache")],
        "dev_conda" => {
            let mut roots = vec![home.join(r".conda\pkgs")];
            for base in [
                home.to_path_buf(),
                local.to_path_buf(),
                home.join("AppData").join("Local").join("Programs"),
            ] {
                roots.extend(
                    [r"miniconda3\pkgs", r"anaconda3\pkgs", r"miniforge3\pkgs"]
                        .map(|p| base.join(p)),
                );
            }
            for disk in fixed_drive_roots() {
                for distro in ["miniconda3", "anaconda3", "miniforge3"] {
                    let base = disk.join(distro);
                    if base.join(r"conda-meta\history").is_file() {
                        roots.push(base.join("pkgs"));
                    }
                }
            }
            return roots;
        }
        "nvidia_compute" => {
            return vec![
                roaming.join(r"NVIDIA\ComputeCache"),
                local.join(r"NVIDIA\OptixCache"),
            ]
        }
        "unreal_ddc" => return vec![local.join(r"UnrealEngine\Common\DerivedDataCache")],
        "adobe_media" => return vec![roaming.join(r"Adobe\Common\Media Cache Files")],
        "ea_web" => {
            let base = local.join(r"EADesktop\cache");
            return vec![
                base.join("qmlcache"),
                base.join("QtWebEngine").join("Default").join("Cache"),
            ];
        }
        "epic_cache" => {
            bases = profile_dirs(&local.join(r"EpicGamesLauncher\Saved"), |s| {
                s == "webcache"
                    || s.strip_prefix("webcache_")
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
            });
        }
        "browser_crash" => {
            return [
                r"Microsoft\Edge",
                r"Google\Chrome",
                r"BraveSoftware\Brave-Browser",
            ]
            .map(|p| local.join(p).join(r"User Data\Crashpad\reports"))
            .to_vec();
        }
        "dev_cargo" => return vec![home.join(r".cargo\registry\cache")],
        "dev_gradle" => return vec![home.join(r".gradle\caches\build-cache-1")],
        _ => return Vec::new(),
    }
    let mut dirs = vec![
        "Code Cache",
        "GPUCache",
        "DawnGraphiteCache",
        "DawnWebGPUCache",
        "GPUPersistentCache",
        "GrShaderCache",
        "ShaderCache",
    ];
    if id != "cloud_web" {
        dirs.push("Cache");
    }
    if matches!(id, "ding_web" | "quark_cache") {
        dirs.extend(["component_crx_cache", "extensions_crx_cache"]);
    }
    bases
        .iter()
        .flat_map(|p| dirs.iter().map(move |sub| p.join(sub)))
        .collect()
}

fn extra_cache_files(id: &str, local: &Path, roaming: &Path, home: &Path) -> Vec<PathBuf> {
    let (age, extensions, depth): (_, Option<&[&str]>, _) = match id {
        "dev_cargo" => (30 * 86400, Some(&["crate"]), 1),
        "dev_gradle" => (30 * 86400, None, 0),
        "browser_crash" | "desktop_crash" => (7 * 86400, Some(&["dmp"]), 0),
        "desktop_logs" => (7 * 86400, Some(&["log", "old", "etl"]), 3),
        "dev_pnpm_meta" | "nvidia_compute" => (7 * 86400, None, 5),
        "dev_electron_builder" => (30 * 86400, Some(&["7z", "zip", "gz"]), 2),
        "dev_conda" => (30 * 86400, Some(&["conda", "bz2"]), 0),
        "adobe_media" => (30 * 86400, Some(&["pek", "cfa"]), 4),
        "unreal_ddc" => (30 * 86400, Some(&["udd"]), 5),
        _ => (MIN_AGE_SECS, None, 5),
    };
    let mut paths = Vec::new();
    for dir in cache_roots(id, local, roaming, home) {
        if !is_local_subpath(&dir) || !dir.is_dir() {
            continue;
        }
        if dir.ancestors().any(is_reparse_point) {
            continue;
        }
        collect_tree_stats(&dir, age, extensions, depth, &mut paths);
    }
    if id == "dev_conda" {
        paths.retain(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".conda") || n.ends_with(".tar.bz2"))
        });
    }
    if id == "dev_gradle" {
        paths.retain(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                matches!(n.len(), 32 | 64) && n.bytes().all(|c| c.is_ascii_hexdigit())
            })
        });
    }
    paths
}

pub fn scan_selected_disk_cleanup_with_progress(
    is_elevated: bool,
    selected_ids: &[String],
    mut on_progress: impl FnMut(u8, &str),
    mut on_rule_done: impl FnMut(&CleanItemReport),
) -> DiskCleanScanReport {
    let selected_set: HashSet<&str> = selected_ids.iter().map(String::as_str).collect();
    clear_cancel();
    let want = |id: &str| !is_cancel_requested() && selected_set.contains(id);
    let total_steps = selected_set.len().max(1);
    on_progress(2, "正在准备按选中项扫描...");
    let mut step: usize = 0;
    macro_rules! report_step {
        ($label:expr) => {{
            step += 1;
            let pct = ((step * 94) / total_steps).clamp(4, 96) as u8;
            on_progress(pct, $label);
        }};
    }
    let start = Instant::now();
    let mut items = Vec::new();
    let mut seen_files = HashSet::new();
    let running = running_process_names();

    let user_profile = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_default();
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| user_profile.join("AppData\\Local"));
    let app_data = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| user_profile.join("AppData\\Roaming"));
    let program_data = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    let sys_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let user_temp = std::env::var_os("TEMP")
        .map(PathBuf::from)
        .filter(|p| is_local_subpath(p) && !protected_root(p))
        .unwrap_or_else(|| local_app_data.join("Temp"));

    // --- 1. 过期文件 ---
    // 1.1 被取代的 WinSxS 组件 (DISM + CBS/WinSxS 诊断回退)
    if want("win_winsxs") {
        on_progress(
            ((step * 94) / total_steps).clamp(2, 95) as u8,
            "正在分析 WinSxS 组件存储...",
        );
        let ws = analyze_winsxs_state(&sys_root, is_elevated);
        let mut stats = WalkStats::default();
        stats.reclaimable_bytes = ws.reclaimable_bytes;
        stats.file_count = ws.file_count;
        stats.sample_paths = ws.sample_paths;
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_winsxs",
            "系统维护",
            "被取代的 WinSxS 组件",
            "分析并清理 Windows 更新后被新版本取代的历史系统组件与旧驱动备份。",
            true,
            None,
            &ws.note,
            false,
            "系统组件清理",
            ws.status_text,
            ws.repair_suggested,
            stats,
            Vec::new(),
            CleanStrategy::DismComponentCleanup {
                recommended: ws.recommended,
            },
            &mut on_rule_done,
        );
        report_step!("被取代的 WinSxS 组件");
    }

    // 1.2 旧版驱动安装包缓存
    if want("win_old_drivers") {
        let drv_dirs = [
            program_data.join(r"NVIDIA Corporation\Downloader"),
            local_app_data.join(r"NVIDIA Corporation\NVIDIA App\ota-artifacts"),
            sys_root.join(r"System32\DriverStore\Temp"),
        ];
        let mut p_drv = Vec::new();
        let mut s_drv = WalkStats::default();
        let mut rec_drv = Vec::new();
        for d in &drv_dirs {
            let st = collect_tree_stats_follow_root(d, MIN_AGE_SECS, None, 3, &mut p_drv, &mut rec_drv);
            s_drv.merge(st);
        }
        let st_txt = format_scan_size(s_drv.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_old_drivers",
            "过期文件",
            "旧版驱动安装包缓存",
            "清理 NVIDIA 下载器与系统 DriverStore\\Temp 中残留的旧驱动安装包。",
            true,
            None,
            "不影响当前已安装驱动与设备功能。",
            true,
            "移入回收站",
            st_txt,
            false,
            s_drv,
            p_drv,
            CleanStrategy::RecyclePaths {
                recreate_dirs: rec_drv,
            },
            &mut on_rule_done,
        );
        report_step!("旧版驱动安装包缓存");
    }

    // 1.3 办公、编辑器与插件旧版本备份
    if want("app_old_addons") {
        let mut stale = Vec::new();
        let mut recreate = Vec::new();
        for arch in ["win-i386", "win-x64"] {
            let pool = app_data.join(r"kingsoft\wps\addons\pool").join(arch);
            if let Some((resolved_pool, _)) = resolve_safe_scan_root(&pool) {
                if let Ok(rd) = fs::read_dir(&resolved_pool) {
                    let dirs: Vec<_> = rd
                        .flatten()
                        .filter_map(|e| {
                            let p = e.path();
                            (p.is_dir() && !is_reparse_point(&p))
                                .then(|| (p, e.file_name().to_string_lossy().to_string()))
                        })
                        .collect();
                    stale.extend(dedup_wps_addon_dirs(&dirs));
                }
            }
        }
        // WeChat 4.x xplugin\plugins\<Name>\<numeric_ver> older non-empty duplicates
        let xw_plugins = app_data.join(r"Tencent\xwechat\xplugin\plugins");
        if let Some((resolved_xp, _)) = resolve_safe_scan_root(&xw_plugins) {
            if let Ok(rd) = fs::read_dir(&resolved_xp) {
                for plug in rd.flatten().take(80) {
                    let pp = plug.path();
                    if !pp.is_dir() || is_reparse_point(&pp) {
                        continue;
                    }
                    if let Ok(vrd) = fs::read_dir(&pp) {
                        let vers: Vec<_> = vrd
                            .flatten()
                            .filter_map(|e| {
                                let vp = e.path();
                                (vp.is_dir() && !is_reparse_point(&vp))
                                    .then(|| (vp, e.file_name().to_string_lossy().to_string()))
                            })
                            .collect();
                        stale.extend(dedup_numeric_plugin_dirs(&vers));
                    }
                }
            }
        }
        // Stale updater .old binaries (e.g. Local\agy\bin\agy.exe.*.old)
        stale.extend(collect_stale_old_updater_binaries(&local_app_data));

        for dotdir in [".vscode", ".cursor", ".antigravity", ".windsurf"] {
            let ext_root = user_profile.join(dotdir).join("extensions");
            if !ext_root.is_dir() || is_reparse_point(&ext_root) {
                continue;
            }
            let json_path = ext_root.join("extensions.json");
            let active_locs: Option<HashSet<String>> = fs::read_to_string(&json_path)
                .ok()
                .and_then(|txt| serde_json::from_str::<serde_json::Value>(&txt).ok())
                .and_then(|v| {
                    v.as_array().map(|arr| {
                        let mut locs = HashSet::new();
                        for item in arr {
                            if let Some(rl) = item.get("relativeLocation").and_then(|x| x.as_str()) {
                                locs.insert(rl.to_ascii_lowercase());
                            }
                            if let Some(p) = item
                                .get("location")
                                .and_then(|l| l.get("path"))
                                .and_then(|x| x.as_str())
                            {
                                if let Some(fname) =
                                    Path::new(p).file_name().and_then(|n| n.to_str())
                                {
                                    locs.insert(fname.to_ascii_lowercase());
                                }
                            }
                        }
                        locs
                    })
                });
            if let Ok(rd) = fs::read_dir(&ext_root) {
                for ent in rd.flatten() {
                    let ep = ent.path();
                    if !ep.is_dir() || is_reparse_point(&ep) {
                        continue;
                    }
                    let dname = ent.file_name().to_string_lossy().to_string();
                    if is_guid_temp_dirname(&dname) {
                        stale.push(ep);
                    } else if let Some(ref locs) = active_locs {
                        let lower = dname.to_ascii_lowercase();
                        if !lower.starts_with('.')
                            && lower != "extensions.json"
                            && !locs.contains(&lower)
                        {
                            stale.push(ep);
                        }
                    }
                }
            }
        }
        let sandbox_bin = user_profile.join(r".codex\.sandbox-bin");
        if sandbox_bin.is_dir() && !is_reparse_point(&sandbox_bin) {
            if let Ok(rd) = fs::read_dir(&sandbox_bin) {
                let files: Vec<_> = rd
                    .flatten()
                    .filter_map(|e| {
                        let p = e.path();
                        let name = e.file_name().to_string_lossy().to_string();
                        let mt = fs::symlink_metadata(&p)
                            .ok()?
                            .modified()
                            .ok()?
                            .duration_since(SystemTime::UNIX_EPOCH)
                            .ok()?
                            .as_secs();
                        p.is_file().then_some((p, name, mt))
                    })
                    .collect();
                stale.extend(dedup_semver_files(&files));
            }
        }
        let ai_tmp = user_profile.join(r".codex\.tmp");
        if ai_tmp.is_dir() && !is_reparse_point(&ai_tmp) {
            recreate.push(ai_tmp.clone());
            let _ = collect_tree_stats(&ai_tmp, MIN_AGE_SECS, None, 3, &mut stale);
        }
        let mut p_old = Vec::new();
        let mut s_old = WalkStats::default();
        for target in &stale {
            if target.is_dir() {
                let st = collect_tree_stats(target, MIN_AGE_SECS, None, 5, &mut p_old);
                s_old.merge(st);
            } else if target.is_file() && !is_excluded_path(target) {
                if let Ok(m) = fs::symlink_metadata(target) {
                    let sz = m.file_size();
                    s_old.reclaimable_bytes += sz;
                    s_old.file_count += 1;
                    s_old.record_sample(sz, target);
                    p_old.push(target.clone());
                }
            }
        }
        let blocker = find_running_blocker(&running, &["wps.exe", "code.exe", "cursor.exe", "weixin.exe"]);
        let st_txt = format_scan_size(s_old.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "app_old_addons",
            "过期文件",
            "办公、编辑器与插件旧版本",
            "清理 WPS 老版本插件、微信 xplugin 冗余旧版、编辑器 .old 备份及旧扩展。",
            false,
            blocker,
            "自动保留最新版本插件、扩展与文档数据，绝不删会话与配置。",
            true,
            "移入回收站",
            st_txt,
            false,
            s_old,
            p_old,
            CleanStrategy::RecyclePaths {
                recreate_dirs: recreate,
            },
            &mut on_rule_done,
        );
        report_step!("办公、编辑器与插件旧版本");
    }

    // 1.4 应用更新器重复安装包与旧热更新备份
    if want("app_updaters") {
        let mut up_paths = Vec::new();
        let mut up_stats = WalkStats::default();
        if let Ok(rd) = fs::read_dir(&local_app_data) {
            for ent in rd.flatten().take(250) {
                let ep = ent.path();
                if !ep.is_dir() || is_reparse_point(&ep) {
                    continue;
                }
                let name = ent.file_name().to_string_lossy().to_ascii_lowercase();
                if name.ends_with("-updater") {
                    let st = collect_tree_stats(&ep, MIN_AGE_SECS, Some(&["exe", "msi"]), 2, &mut up_paths);
                    up_stats.merge(st);
                }
            }
        }
        let pkg_root = local_app_data.join("Packages");
        if pkg_root.is_dir() && !is_reparse_point(&pkg_root) {
            if let Ok(rd) = fs::read_dir(&pkg_root) {
                for ent in rd.flatten().take(160) {
                    let msix = ent.path().join(r"LocalCache\windows-updates\prepared.msix");
                    if msix.is_file() && !is_reparse_point(&msix) {
                        if let Ok(m) = fs::symlink_metadata(&msix) {
                            if !is_recent_file(m.modified().ok(), SystemTime::now(), MIN_AGE_SECS) {
                                let sz = m.file_size();
                                up_stats.reclaimable_bytes += sz;
                                up_stats.file_count += 1;
                                up_stats.record_sample(sz, &msix);
                                up_paths.push(msix);
                            }
                        }
                    }
                }
            }
        }
        let tauri_root = local_app_data.join("tauri");
        if tauri_root.is_dir() && !is_reparse_point(&tauri_root) {
            if let Ok(rd) = fs::read_dir(&tauri_root) {
                for ent in rd.flatten() {
                    let ep = ent.path();
                    if ep.is_dir()
                        && !is_reparse_point(&ep)
                        && ent
                            .file_name()
                            .to_string_lossy()
                            .to_ascii_lowercase()
                            .starts_with("wixtools")
                    {
                        let st = collect_tree_stats(&ep, MIN_AGE_SECS, None, 3, &mut up_paths);
                        up_stats.merge(st);
                    }
                }
            }
        }
        let st_txt = format_scan_size(up_stats.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "app_updaters",
            "过期文件",
            "应用更新器重复安装包",
            "清理 LocalAppData 下的 *-updater 安装包、prepared.msix 与 WixTools 旧版本工具缓存。",
            false,
            None,
            "仅清理已归档下载的安装器包，不影响当前运行中的软件。",
            true,
            "移入回收站",
            st_txt,
            false,
            up_stats,
            up_paths,
            CleanStrategy::RecyclePaths {
                recreate_dirs: Vec::new(),
            },
            &mut on_rule_done,
        );
        report_step!("应用更新器重复安装包");
    }

    // 1.5 已停用品牌管家残留 (ProgramData\HONOR & Huawei)
    if want("oem_leftovers") {
        let mut p_oem = Vec::new();
        let mut s_oem = WalkStats::default();
        let mut rec_oem = Vec::new();
        let oem_running = find_running_blocker(
            &running,
            &["mbamainservice.exe", "osdserver.exe", "hnupdateservice.exe", "hccore.exe"],
        );
        for oem in ["HONOR", "Huawei"] {
            let root = program_data.join(oem);
            if !root.is_dir() || is_reparse_point(&root) {
                continue;
            }
            if is_elevated {
                let target_subs = if oem_running.is_some() {
                    vec!["werdump", "Logs", r"log\usr"]
                } else {
                    vec!["werdump", "Logs", "log", "HunterCamp", "UseMachineSkills", "HnUpdate"]
                };
                for sub in target_subs {
                    let c = root.join(sub);
                    let st = collect_tree_stats_follow_root(&c, MIN_AGE_SECS, None, 4, &mut p_oem, &mut rec_oem);
                    s_oem.merge(st);
                }
            }
        }
        let st_txt = if !is_elevated && s_oem.file_count == 0 {
            "需管理员权限".to_string()
        } else {
            format_scan_size(s_oem.reclaimable_bytes)
        };
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "oem_leftovers",
            "过期文件",
            "已停用品牌管家残留",
            "清理 ProgramData\\HONOR / Huawei 中停服后的荣耀管家日志、游戏清单及更新缓存。",
            true,
            oem_running,
            "检测到官方服务仍在运行时仅扫日志与转储，不干扰现役组件。",
            false,
            "移入回收站",
            st_txt,
            false,
            s_oem,
            p_oem,
            CleanStrategy::RecyclePaths {
                recreate_dirs: rec_oem,
            },
            &mut on_rule_done,
        );
        report_step!("已停用品牌管家残留");
    }

    // --- 2. 系统相关 ---
    // 2.1 Windows 报告
    if want("win_wer") {
        let wer_dirs = [
            program_data.join(r"Microsoft\Windows\WER\ReportArchive"),
            program_data.join(r"Microsoft\Windows\WER\ReportQueue"),
            program_data.join(r"Microsoft\Windows\WER\Temp"),
            local_app_data.join(r"Microsoft\Windows\WER\ReportArchive"),
            local_app_data.join(r"Microsoft\Windows\WER\ReportQueue"),
        ];
        let mut p_wer = Vec::new();
        let mut s_wer = WalkStats::default();
        let mut rec_wer = Vec::new();
        for d in &wer_dirs {
            let st = collect_tree_stats_follow_root(d, MIN_AGE_SECS, None, 4, &mut p_wer, &mut rec_wer);
            s_wer.merge(st);
        }
        let st_txt = format_scan_size(s_wer.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_wer",
            "系统相关",
            "Windows 报告",
            "清理 Windows 错误报告归档与队列文件 (WER)。",
            is_elevated,
            None,
            "保留 WER 容器目录，仅清理历史报错报告。",
            true,
            "移入回收站",
            st_txt,
            false,
            s_wer,
            p_wer,
            CleanStrategy::RecyclePaths {
                recreate_dirs: rec_wer,
            },
            &mut on_rule_done,
        );
        report_step!("Windows 报告");
    }

    // 2.2 Windows 事件与安装日志
    if want("win_cbs_logs") {
        let log_dirs = [
            sys_root.join("Logs"),
            program_data.join(r"USOShared\Logs"),
            sys_root.join("Panther"),
        ];
        let mut p_logs = Vec::new();
        let mut s_logs = WalkStats::default();
        let mut rec_logs = Vec::new();
        for d in &log_dirs {
            let st = collect_tree_stats_follow_root(
                d,
                7 * 86400,
                Some(&["log", "etl", "cab", "txt"]),
                4,
                &mut p_logs,
                &mut rec_logs,
            );
            s_logs.merge(st);
        }
        p_logs.retain(|p| {
            !p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.eq_ignore_ascii_case("CBS.log") || n.eq_ignore_ascii_case("dism.log")
            })
        });
        let st_txt = if !is_elevated && s_logs.file_count == 0 {
            "需管理员权限".to_string()
        } else {
            format_scan_size(s_logs.reclaimable_bytes)
        };
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_cbs_logs",
            "系统相关",
            "Windows 事件与安装日志",
            "清理系统更新安装记录及 CBS / DISM / USO 历史诊断日志。",
            true,
            None,
            "保留最近 7 天的记录以及当前 CBS.log 和 DISM.log。",
            true,
            "移入回收站",
            st_txt,
            false,
            s_logs,
            p_logs,
            CleanStrategy::RecyclePaths {
                recreate_dirs: rec_logs,
            },
            &mut on_rule_done,
        );
        report_step!("Windows 事件与安装日志");
    }

    // 2.3 系统错误转储与内存快照
    if want("win_dumps") {
        let mut p_dmp = Vec::new();
        let mut s_dmp = WalkStats::default();
        let crash_dir = local_app_data.join("CrashDumps");
        let (s_u, p_u) =
            collect_direct_children_stats(&crash_dir, MIN_AGE_SECS, Some(&["dmp", "hdmp", "mdmp"]));
        s_dmp.merge(s_u);
        p_dmp.extend(p_u);

        if is_elevated {
            for d in [sys_root.join("Minidump"), sys_root.join("LiveKernelReports")] {
                let st = collect_tree_stats(&d, MIN_AGE_SECS, Some(&["dmp"]), 2, &mut p_dmp);
                s_dmp.merge(st);
            }
            let mem_dmp = sys_root.join("MEMORY.DMP");
            if mem_dmp.is_file() {
                if let Ok(m) = fs::symlink_metadata(&mem_dmp) {
                    if !is_recent_file(m.modified().ok(), SystemTime::now(), MIN_AGE_SECS) {
                        let sz = m.file_size();
                        s_dmp.reclaimable_bytes += sz;
                        s_dmp.file_count += 1;
                        s_dmp.record_sample(sz, &mem_dmp);
                        p_dmp.push(mem_dmp);
                    }
                }
            }
        }
        let st_txt = format_scan_size(s_dmp.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_dumps",
            "系统相关",
            "系统错误转储与内存快照",
            "清理蓝屏 Minidump、系统 MEMORY.DMP 与应用程序 CrashDumps 转储。",
            is_elevated,
            None,
            "蓝屏或程序崩溃排查完成后可放心清理。",
            true,
            "移入回收站",
            st_txt,
            false,
            s_dmp,
            p_dmp,
            CleanStrategy::RecyclePaths {
                recreate_dirs: vec![crash_dir, sys_root.join("Minidump")],
            },
            &mut on_rule_done,
        );
        report_step!("系统错误转储与内存快照");
    }

    // 2.4 Windows 下载缓存
    if want("win_update_dl") {
        let wu_dl = sys_root.join(r"SoftwareDistribution\Download");
        let mut p_wu = Vec::new();
        let s_wu = if is_elevated {
            collect_tree_stats(&wu_dl, MIN_AGE_SECS, None, 4, &mut p_wu)
        } else {
            WalkStats::default()
        };
        let st_txt = if !is_elevated && s_wu.file_count == 0 {
            "需管理员权限".to_string()
        } else {
            format_scan_size(s_wu.reclaimable_bytes)
        };
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_update_dl",
            "系统维护",
            "Windows 下载缓存",
            "清理 SoftwareDistribution\\Download 中已安装或过期的更新下载缓存。",
            true,
            None,
            "更新服务正在运行或状态未知时跳过，不更改服务状态。",
            is_elevated,
            "移入回收站",
            st_txt,
            false,
            s_wu,
            p_wu,
            CleanStrategy::RecyclePaths {
                recreate_dirs: vec![wu_dl],
            },
            &mut on_rule_done,
        );
        report_step!("Windows 下载缓存");
    }

    // 2.5 传递优化缓存
    if want("win_delivery_opt") {
        let do_dirs = [
            program_data.join(r"Microsoft\Windows\DeliveryOptimization\Cache"),
            sys_root.join(r"SoftwareDistribution\DeliveryOptimization\Cache"),
            sys_root.join(
                r"ServiceProfiles\NetworkService\AppData\Local\Microsoft\Windows\DeliveryOptimization\Cache",
            ),
        ];
        let mut p_do = Vec::new();
        let mut s_do = WalkStats::default();
        for d in &do_dirs {
            let st = collect_tree_stats(d, MIN_AGE_SECS, None, 4, &mut p_do);
            s_do.merge(st);
        }
        let st_txt = if !is_elevated && s_do.file_count == 0 {
            "需管理员权限".to_string()
        } else {
            format_scan_size(s_do.reclaimable_bytes)
        };
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_delivery_opt",
            "系统相关",
            "传递优化缓存",
            "清理 Windows 传递优化在本地留存的分发缓存块。",
            true,
            None,
            "清理后不会影响系统正常更新。",
            true,
            "移入回收站",
            st_txt,
            false,
            s_do,
            p_do,
            CleanStrategy::RecyclePaths {
                recreate_dirs: do_dirs.to_vec(),
            },
            &mut on_rule_done,
        );
        report_step!("传递优化缓存");
    }

    // 2.6 零售演示离线内容
    if want("win_retail_demo") {
        let retail_dirs = [program_data.join(r"Microsoft\Windows\RetailDemo")];
        let mut p_ret = Vec::new();
        let mut s_ret = WalkStats::default();
        for d in &retail_dirs {
            let st = collect_tree_stats(d, MIN_AGE_SECS, None, 3, &mut p_ret);
            s_ret.merge(st);
        }
        let st_txt = format_scan_size(s_ret.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_retail_demo",
            "系统相关",
            "零售演示离线内容",
            "清理未激活演示模式的 Windows RetailDemo 离线示例缓存。",
            true,
            None,
            "保留 RetailDemo 根容器，普通设备可安全释放。",
            true,
            "移入回收站",
            st_txt,
            false,
            s_ret,
            p_ret,
            CleanStrategy::RecyclePaths {
                recreate_dirs: retail_dirs.to_vec(),
            },
            &mut on_rule_done,
        );
        report_step!("零售演示离线内容");
    }

    // --- 3. 缓存文件 ---
    for &(id, category, title, desc, note, default, admin) in EXTRA_CACHE_SPECS {
        if !want(id) {
            continue;
        }
        let paths = extra_cache_files(id, &local_app_data, &app_data, &user_profile);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            id,
            category,
            title,
            desc,
            admin,
            None,
            note,
            default,
            "按扫描结果清理",
            "0 B".into(),
            false,
            WalkStats::default(),
            paths,
            CleanStrategy::RecyclePaths {
                recreate_dirs: Vec::new(),
            },
            &mut on_rule_done,
        );
        report_step!(title);
    }

    // 3.1 NuGet / 开发包管理缓存 (支持跨联接解析)
    if want("dev_toolchains") {
        let mut dev_specs: Vec<(&str, Option<&str>, PathBuf)> = vec![
            ("dev_uv", Some("UV_CACHE_DIR"), local_app_data.join(r"uv\cache")),
            ("dev_pip", Some("PIP_CACHE_DIR"), local_app_data.join(r"pip\cache")),
            ("dev_npm_local", Some("npm_config_cache"), local_app_data.join("npm-cache")),
            ("dev_npm_roaming", None, app_data.join("npm-cache")),
            (
                "dev_pnpm_store",
                Some("PNPM_STORE_DIR"),
                local_app_data.join(r"pnpm\store"),
            ),
            (
                "dev_pnpm_store_legacy",
                None,
                user_profile.join(".pnpm-store"),
            ),
            ("dev_nuget_v3", None, local_app_data.join(r"NuGet\v3-cache")),
            ("dev_nuget_pkgs", Some("NUGET_PACKAGES"), user_profile.join(r".nuget\packages")),
            ("dev_go_build", Some("GOCACHE"), local_app_data.join("go-build")),
            ("dev_electron", Some("ELECTRON_CACHE"), local_app_data.join(r"electron\Cache")),
        ];
        if Path::new(r"D:\DirMove\DevCache\pnpm-store").is_dir() {
            dev_specs.push(("dev_pnpm_d", None, PathBuf::from(r"D:\DirMove\DevCache\pnpm-store")));
        }
        let mut p_dev = Vec::new();
        let mut seen_dev_files = HashSet::new();
        let mut s_dev = WalkStats::default();
        let mut recreate = Vec::new();
        let mut seen_roots = HashSet::new();
        for (kind, env_var, fallback) in dev_specs {
            let root = env_var
                .and_then(std::env::var_os)
                .map(PathBuf::from)
                .filter(|p| p.exists())
                .unwrap_or_else(|| fallback.clone());
            let Some((resolved, was_junction)) = resolve_safe_scan_root(&root) else {
                continue;
            };
            // Cache environment variables may accidentally refer to a home or install directory.
            let leaf = resolved
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let expected = match kind {
                "dev_uv" => matches!(leaf.as_str(), "cache" | "uv-cache"),
                "dev_pip" => matches!(leaf.as_str(), "cache" | "pip-cache"),
                "dev_npm_local" | "dev_npm_roaming" => leaf == "npm-cache",
                "dev_nuget_pkgs" => matches!(leaf.as_str(), "packages" | "nuget-packages"),
                "dev_nuget_v3" => leaf == "v3-cache",
                "dev_go_build" => matches!(leaf.as_str(), "go-build" | "go-cache"),
                "dev_electron" => matches!(leaf.as_str(), "cache" | "electron-cache"),
                _ => matches!(leaf.as_str(), "store" | "pnpm-store" | ".pnpm-store"),
            };
            if !expected || !seen_roots.insert(resolved.to_string_lossy().to_ascii_lowercase()) {
                continue;
            }
            if !was_junction {
                recreate.push(resolved.clone());
            }
            let mut local_paths = Vec::new();
            let st = collect_tree_stats_impl(&resolved, MIN_AGE_SECS, None, 6, true, &mut local_paths);
            s_dev.merge(st);
            for fp in local_paths {
                if seen_dev_files.insert(fp.to_string_lossy().to_ascii_lowercase()) {
                    p_dev.push(fp);
                }
            }
        }
        let st_txt = format_scan_size(s_dev.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "dev_toolchains",
            "开发工具",
            "NuGet / 开发包管理缓存",
            "跨联接清理 NuGet、pip、npm、pnpm、uv、Go build 与 Electron 下载缓存。",
            false,
            None,
            "只处理预览内的缓存文件。保留工具安装目录，后续构建可能需要重新下载依赖。",
            false,
            "按扫描结果清理",
            st_txt,
            false,
            s_dev,
            p_dev,
            CleanStrategy::RecyclePaths {
                recreate_dirs: recreate,
            },
            &mut on_rule_done,
        );
        report_step!("NuGet / 开发包管理缓存");
    }

    // 3.2 系统缩略图与图标缓存
    if want("win_thumb_cache") {
        let explorer_dir = local_app_data.join(r"Microsoft\Windows\Explorer");
        let (_s_th, p_th) =
            collect_direct_children_stats(&explorer_dir, 0, Some(&["db"]));
        let p_filtered: Vec<PathBuf> = p_th
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| {
                        let nl = n.to_ascii_lowercase();
                        nl.starts_with("thumbcache_") || nl.starts_with("iconcache_")
                    })
                    .unwrap_or(false)
            })
            .collect();
        let mut stats = WalkStats::default();
        for p in &p_filtered {
            if let Ok(m) = fs::symlink_metadata(p) {
                let sz = m.file_size();
                stats.reclaimable_bytes = stats.reclaimable_bytes.saturating_add(sz);
                stats.file_count += 1;
                stats.record_sample(sz, p);
            }
        }
        let st_txt = format_scan_size(stats.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_thumb_cache",
            "缓存文件",
            "系统缩略图与图标缓存",
            "清理资源管理器缩略图与图标历史缓存文件。",
            false,
            None,
            "正在被 Explorer 使用的当前缓存文件会自动跳过。",
            true,
            "移入回收站",
            st_txt,
            false,
            stats,
            p_filtered,
            CleanStrategy::RecyclePaths {
                recreate_dirs: Vec::new(),
            },
            &mut on_rule_done,
        );
        report_step!("系统缩略图与图标缓存");
    }

    // 3.3 浏览器与 WebView2 缓存 (支持安全跨盘目录联接)
    if want("chromium_webcache") {
        let mut web_dirs = Vec::new();
        let whitelist = [
            "Cache",
            "Code Cache",
            "GPUCache",
            "GPUPersistentCache",
            "DawnGraphiteCache",
            "DawnWebGPUCache",
            "Shared Dictionary",
            "GrShaderCache",
            "ShaderCache",
            "component_crx_cache",
            "extensions_crx_cache",
        ];
        for rel in [
            r"Microsoft\Edge\User Data",
            r"Microsoft\Edge Beta\User Data",
            r"Microsoft\Edge Dev\User Data",
            r"Google\Chrome\User Data",
            r"Google\Chrome Beta\User Data",
            r"Google\Chrome SxS\User Data",
            r"Chromium\User Data",
            r"BraveSoftware\Brave-Browser\User Data",
            r"Vivaldi\User Data",
        ] {
            for base in chromium_profiles(&local_app_data.join(rel)) {
                for w in whitelist {
                    let cand = base.join(w);
                    if cand.exists() {
                        web_dirs.push(cand);
                    }
                }
            }
        }
        for updater_cache in [
            local_app_data.join(r"Google\GoogleUpdater\crx_cache"),
            local_app_data.join(r"Microsoft\EdgeUpdate\Download"),
        ] {
            if updater_cache.exists() {
                web_dirs.push(updater_cache);
            }
        }
        for parent in [&app_data, &local_app_data] {
            if let Ok(rd) = fs::read_dir(parent) {
                for app in rd.flatten().take(180) {
                    let ap = app.path();
                    if !ap.is_dir() || is_reparse_point(&ap) || is_excluded_path(&ap) {
                        continue;
                    }
                    for w in [
                        "Cache",
                        "Code Cache",
                        "GPUCache",
                        "DawnGraphiteCache",
                        "DawnWebGPUCache",
                    ] {
                        let c1 = ap.join(w);
                        if c1.exists()
                            && (ap.join("Local State").is_file()
                                || ap.join("Preferences").is_file())
                            && !matches!(
                                app.file_name()
                                    .to_string_lossy()
                                    .to_ascii_lowercase()
                                    .as_str(),
                                "discord" | "discordcanary" | "discordptb" | "slack"
                            )
                        {
                            web_dirs.push(c1);
                        }
                        let c2 = ap.join("EBWebView").join("Default").join(w);
                        if c2.exists() {
                            web_dirs.push(c2);
                        }
                    }
                    let partitions = ap.join("Partitions");
                    if partitions.is_dir() && !is_reparse_point(&partitions) {
                        if let Ok(prd) = fs::read_dir(&partitions) {
                            for p in prd.flatten().take(12) {
                                for w in ["Cache", "Code Cache", "GPUCache"] {
                                    let cand = p.path().join(w);
                                    if cand.exists() {
                                        web_dirs.push(cand);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let mut resolved_targets = Vec::new();
        let mut recreate = Vec::new();
        let mut seen = HashSet::new();
        for cand in web_dirs {
            if let Some((res, was_j)) = resolve_safe_scan_root(&cand) {
                if seen.insert(res.to_string_lossy().to_ascii_lowercase()) {
                    if !was_j {
                        recreate.push(res.clone());
                    }
                    resolved_targets.push(res);
                }
            }
        }
        let mut p_web = Vec::new();
        let mut s_web = WalkStats::default();
        for d in &resolved_targets {
            let st = collect_tree_stats_impl(d, MIN_AGE_SECS, None, 4, true, &mut p_web);
            s_web.merge(st);
        }
        let blocker = find_running_blocker(&running, &["msedge.exe", "chrome.exe", "code.exe"]);
        let st_txt = format_scan_size(s_web.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "chromium_webcache",
            "缓存文件",
            "浏览器与 WebView2 缓存",
            "跨联接清理 Edge、Chrome、通用浏览器内核与 Electron / WebView2 静态资源缓存。",
            false,
            blocker,
            "严格保留 Cookie、登录密码、书签扩展及 Local Storage；关闭浏览器后清理更彻底。",
            true,
            "移入回收站",
            st_txt,
            false,
            s_web,
            p_web,
            CleanStrategy::RecyclePaths {
                recreate_dirs: recreate,
            },
            &mut on_rule_done,
        );
        report_step!("浏览器与 WebView2 缓存");
    }

    // 3.3.5 微信 4.x 与 QQ 可再生缓存
    if want("wechat_qq_caches") {
        let mut wx_dirs = Vec::new();
        if let Some((xw_root, _)) = resolve_safe_scan_root(&app_data.join(r"Tencent\xwechat")) {
            for sub in ["log", r"crashinfo\reports", r"radium\cache", r"update\download"] {
                let p = xw_root.join(sub);
                if p.is_dir() && !is_reparse_point(&p) {
                    wx_dirs.push(p);
                }
            }
            let prof_root = xw_root.join(r"radium\web\profiles");
            if prof_root.is_dir() && !is_reparse_point(&prof_root) {
                if let Ok(rd) = fs::read_dir(&prof_root) {
                    for prof in rd.flatten().take(40) {
                        let pp = prof.path();
                        if !pp.is_dir() || is_reparse_point(&pp) {
                            continue;
                        }
                        for safe_sub in [
                            "Cache",
                            "Code Cache",
                            "GPUCache",
                            "DawnGraphiteCache",
                            "DawnWebGPUCache",
                            "Shared Dictionary",
                        ] {
                            let sp = pp.join(safe_sub);
                            if sp.is_dir() && !is_reparse_point(&sp) {
                                wx_dirs.push(sp);
                            }
                        }
                    }
                }
            }
        }
        for tdir in [
            app_data.join(r"Tencent\QQNT\STemp"),
            app_data.join(r"Tencent\Androws\ams_cache"),
            app_data.join(r"Tencent\QQLive\Log"),
            local_app_data.join(r"Tencent\Wemeet\Logs"),
        ] {
            if let Some((r, _)) = resolve_safe_scan_root(&tdir) {
                wx_dirs.push(r);
            }
        }
        let mut p_wx = Vec::new();
        let mut s_wx = WalkStats::default();
        let mut recreate_wx = Vec::new();
        for d in &wx_dirs {
            recreate_wx.push(d.clone());
            let st = collect_tree_stats_impl(d, MIN_AGE_SECS, None, 4, true, &mut p_wx);
            s_wx.merge(st);
        }
        let blocker = find_running_blocker(&running, &["weixin.exe", "wechatappex.exe", "qq.exe"]);
        let st_txt = format_scan_size(s_wx.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "wechat_qq_caches",
            "缓存文件",
            "微信与 QQ 可再生缓存",
            "跨联接清理微信 4.x 运行日志与内嵌网页安全缓存、QQNT STemp 与腾讯会议日志。",
            false,
            blocker,
            "严格保留聊天记录、联系人数据库、Local Storage 与 Network；运行中锁定文件自动跳过。",
            true,
            "移入回收站",
            st_txt,
            false,
            s_wx,
            p_wx,
            CleanStrategy::RecyclePaths {
                recreate_dirs: recreate_wx,
            },
            &mut on_rule_done,
        );
        report_step!("微信与 QQ 可再生缓存");
    }

    // 3.4 编辑器与 AI 工具应用缓存
    if want("ide_app_caches") {
        let mut ide_dirs = Vec::new();
        for ide in ["Code", "Cursor", "Antigravity", "Windsurf"] {
            for base_root in [&app_data, &local_app_data] {
                let base = base_root.join(ide);
                if let Some((resolved, _)) = resolve_safe_scan_root(&base) {
                    for sub in ["CachedExtensionVSIXs", "CachedData", "logs", "Crashpad"] {
                        let c = resolved.join(sub);
                        if c.is_dir() && !is_reparse_point(&c) {
                            ide_dirs.push(c);
                        }
                    }
                }
            }
        }
        for ai_log in [
            user_profile.join(r".codex\log"),
            user_profile.join(r".gemini\logs"),
            local_app_data.join(r"Codex\Logs"),
            local_app_data.join(r"agy\logs"),
            local_app_data.join(r"agy\CachedData"),
            local_app_data.join(r"agy\Crashpad"),
        ] {
            if let Some((resolved, _)) = resolve_safe_scan_root(&ai_log) {
                ide_dirs.push(resolved);
            }
        }
        let mut p_ide = Vec::new();
        let mut s_ide = WalkStats::default();
        for d in &ide_dirs {
            let st = collect_tree_stats_impl(d, MIN_AGE_SECS, None, 4, true, &mut p_ide);
            s_ide.merge(st);
        }
        let blocker = find_running_blocker(&running, &["code.exe", "cursor.exe", "windsurf.exe"]);
        let st_txt = format_scan_size(s_ide.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "ide_app_caches",
            "缓存文件",
            "编辑器与 AI 工具应用缓存",
            "清理 VS Code、Cursor、Antigravity、Windsurf、Codex 与 Gemini 客户端缓存及日志。",
            false,
            blocker,
            "绝不清理 AI 会话数据库、用户项目目录或插件配置。",
            true,
            "移入回收站",
            st_txt,
            false,
            s_ide,
            p_ide,
            CleanStrategy::RecyclePaths {
                recreate_dirs: ide_dirs,
            },
            &mut on_rule_done,
        );
        report_step!("编辑器与 AI 工具应用缓存");
    }

    // 3.5 WPS 与 Adobe 可再生缓存
    if want("wps_adobe_caches") {
        let mut wps_adobe_dirs = vec![
            app_data.join(r"kingsoft\office6\cache"),
            app_data.join(r"kingsoft\office6\log"),
            app_data.join("com.adobe.dunamis"),
        ];
        for adobe_tmp in ["Adobe", "AdobeVulcan", "CreativeCloud", "NGL", "skyeTemp"] {
            wps_adobe_dirs.push(user_temp.join(adobe_tmp));
        }
        let mut p_wa = Vec::new();
        let mut s_wa = WalkStats::default();
        let mut rec_wa = Vec::new();
        for d in &wps_adobe_dirs {
            let st = collect_tree_stats_follow_root(d, MIN_AGE_SECS, None, 4, &mut p_wa, &mut rec_wa);
            s_wa.merge(st);
        }
        let st_txt = format_scan_size(s_wa.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "wps_adobe_caches",
            "缓存文件",
            "WPS 与 Adobe 可再生缓存",
            "清理 WPS Office 缓存日志、Adobe 遥测日志与安装临时目录。",
            false,
            None,
            "严格排除 WPS Cloud Files 与用户个人文档目录。",
            true,
            "移入回收站",
            st_txt,
            false,
            s_wa,
            p_wa,
            CleanStrategy::RecyclePaths {
                recreate_dirs: rec_wa,
            },
            &mut on_rule_done,
        );
        report_step!("WPS 与 Adobe 可再生缓存");
    }

    // 3.6 Steam 下载与网页缓存
    if want("steam_caches") {
        let mut steam_dirs = Vec::new();
        if let Some(steam_path) = registry::read_hkcu_string(r"Software\Valve\Steam", "SteamPath") {
            let sroot = PathBuf::from(steam_path.replace('/', "\\"));
            if let Some((sr, _)) = resolve_safe_scan_root(&sroot) {
                for sub in ["package", "logs", "appcache"] {
                    let c = sr.join(sub);
                    if c.is_dir() && !is_reparse_point(&c) {
                        steam_dirs.push(c);
                    }
                }
            }
        }
        for sub in ["Cache", "Code Cache", "GPUCache", "DawnGraphiteCache", "DawnWebGPUCache"] {
            let hc = local_app_data.join(r"Steam\htmlcache\Default").join(sub);
            if let Some((r, _)) = resolve_safe_scan_root(&hc) {
                steam_dirs.push(r);
            }
        }
        let mut p_st = Vec::new();
        let mut s_st = WalkStats::default();
        for d in &steam_dirs {
            let st = collect_tree_stats_impl(d, MIN_AGE_SECS, None, 4, true, &mut p_st);
            s_st.merge(st);
        }
        let blocker = find_running_blocker(&running, &["steam.exe"]);
        let st_txt = format_scan_size(s_st.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "steam_caches",
            "游戏与创作",
            "Steam 下载与网页缓存",
            "清理 Steam 更新安装残留包、客户端日志、appcache 与内置网页缓存。",
            false,
            blocker,
            "严格排除 steamapps\\common 游戏本体及 userdata 本地存档。",
            false,
            "移入回收站",
            st_txt,
            false,
            s_st,
            p_st,
            CleanStrategy::RecyclePaths {
                recreate_dirs: steam_dirs,
            },
            &mut on_rule_done,
        );
        report_step!("Steam 下载与网页缓存");
    }

    // 3.7 DirectX / NVIDIA / AMD / Intel 着色器缓存
    if want("gpu_shaders") {
        let shader_dirs = [
            local_app_data.join(r"NVIDIA\DXCache"),
            local_app_data.join(r"NVIDIA\GLCache"),
            local_app_data.join(r"NVIDIA Corporation\NV_Cache"),
            local_app_data.join(r"AMD\DxCache"),
            local_app_data.join(r"AMD\GLCache"),
            local_app_data.join("D3DSCache"),
            user_profile.join(r"AppData\LocalLow\Intel\ShaderCache"),
        ];
        let mut paths = Vec::new();
        let mut stats = WalkStats::default();
        let mut rec_sh = Vec::new();
        for d in &shader_dirs {
            let st = collect_tree_stats_follow_root(d, MIN_AGE_SECS, None, 3, &mut paths, &mut rec_sh);
            stats.merge(st);
        }
        let st_txt = format_scan_size(stats.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "gpu_shaders",
            "游戏与创作",
            "DirectX / NVIDIA / AMD 着色器缓存",
            "清理显卡驱动和 DirectX 图形着色器预编译缓存。",
            false,
            None,
            "已保护 NVIDIA\\NGX (DLSS)；清理后首次进入游戏可能重新编译着色器。",
            false,
            "移入回收站",
            st_txt,
            false,
            stats,
            paths,
            CleanStrategy::RecyclePaths {
                recreate_dirs: rec_sh,
            },
            &mut on_rule_done,
        );
        report_step!("显卡与 DirectX 着色器缓存");
    }

    // --- 4. 临时文件 ---
    // 4.1 用户临时文件
    if want("win_user_temp") {
        let mut paths = Vec::new();
        let mut rec_ut = Vec::new();
        let stats = collect_tree_stats_follow_root(&user_temp, MIN_AGE_SECS, None, 4, &mut paths, &mut rec_ut);
        let st_txt = format_scan_size(stats.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_user_temp",
            "临时文件",
            "用户临时文件",
            "清理当前用户 %TEMP% 目录下的历史解包及临时文件。",
            false,
            None,
            "自动跳过近 10 分钟内有写入的活动临时文件。",
            true,
            "移入回收站",
            st_txt,
            false,
            stats,
            paths,
            CleanStrategy::RecyclePaths {
                recreate_dirs: rec_ut,
            },
            &mut on_rule_done,
        );
        report_step!("用户临时文件");
    }

    // 4.2 系统临时文件
    if want("win_sys_temp") {
        let win_temp = sys_root.join("Temp");
        let mut p1 = Vec::new();
        let s1 = if is_elevated {
            collect_tree_stats(&win_temp, MIN_AGE_SECS, None, 4, &mut p1)
        } else {
            WalkStats::default()
        };
        let st_txt = if !is_elevated && s1.file_count == 0 {
            "需管理员权限".to_string()
        } else {
            format_scan_size(s1.reclaimable_bytes)
        };
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_sys_temp",
            "临时文件",
            "系统临时文件",
            "清理 %SystemRoot%\\Temp 目录中的历史临时文件。",
            true,
            None,
            "自动跳过运行中占用的系统文件。",
            is_elevated,
            "移入回收站",
            st_txt,
            false,
            s1,
            p1,
            CleanStrategy::RecyclePaths {
                recreate_dirs: vec![win_temp],
            },
            &mut on_rule_done,
        );
        report_step!("系统临时文件");
    }

    // 4.2.5 UWP 应用临时状态目录
    if want("win_uwp_temp") {
        let mut uwp_dirs = Vec::new();
        let pkg_root = local_app_data.join("Packages");
        if pkg_root.is_dir() && !is_reparse_point(&pkg_root) {
            if let Ok(rd) = fs::read_dir(&pkg_root) {
                for ent in rd.flatten().take(180) {
                    let ep = ent.path();
                    if !ep.is_dir() || is_reparse_point(&ep) {
                        continue;
                    }
                    for sub in ["TempState", r"AC\Temp"] {
                        let c = ep.join(sub);
                        if c.is_dir() && !is_reparse_point(&c) {
                            uwp_dirs.push(c);
                        }
                    }
                }
            }
        }
        let mut p_uwp = Vec::new();
        let mut s_uwp = WalkStats::default();
        for d in &uwp_dirs {
            let st = collect_tree_stats(d, MIN_AGE_SECS, None, 3, &mut p_uwp);
            s_uwp.merge(st);
        }
        let st_txt = format_scan_size(s_uwp.reclaimable_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_uwp_temp",
            "临时文件",
            "UWP 应用临时状态目录",
            "清理微软商店应用 Packages\\*\\TempState 与 AC\\Temp 过期缓存。",
            false,
            None,
            "不影响应用设置与用户个人数据。",
            true,
            "移入回收站",
            st_txt,
            false,
            s_uwp,
            p_uwp,
            CleanStrategy::RecyclePaths {
                recreate_dirs: uwp_dirs,
            },
            &mut on_rule_done,
        );
        report_step!("UWP 应用临时状态目录");
    }

    // 4.3 回收站
    let recycle = if want("win_recycle_bin") {
        scan_recycle_bin()
    } else {
        RecycleBinReport::default()
    };
    if want("win_recycle_bin") {
        on_progress(
            ((step * 94) / total_steps).clamp(4, 96) as u8,
            "正在统计回收站...",
        );
        let st_txt = format_scan_size(recycle.total_bytes);
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_recycle_bin",
            "临时文件",
            "回收站",
            "统计并清空 Windows 系统回收站中的所有已删除文件。",
            false,
            None,
            "勾选后点击清理将直接清空回收站并永久释放空间，不可撤销。",
            false,
            "清空回收站",
            st_txt,
            false,
            WalkStats {
                reclaimable_bytes: recycle.total_bytes,
                hardlink_skipped_bytes: 0,
                file_count: recycle.total_items,
                sample_paths: recycle.per_drive.clone(),
                top_samples: BinaryHeap::new(),
            },
            Vec::new(),
            CleanStrategy::EmptyRecycleBin {
                preview: recycle.clone(),
            },
            &mut on_rule_done,
        );
        report_step!("回收站");
    }

    // --- 5. 深度优化与驱动 ---
    // 5.1 冗余第三方驱动包 (pnputil)
    if want("win_old_pnp_drivers") {
        on_progress(
            ((step * 94) / total_steps).clamp(4, 96) as u8,
            "正在核对 DriverStore 第三方驱动版本...",
        );
        let drv_res = scan_stale_oem_drivers(&sys_root);
        let st_txt = if !is_elevated && drv_res.oem_infs.is_empty() {
            "0 B (清理需管理员)".to_string()
        } else {
            format_scan_size(drv_res.total_bytes)
        };
        let mut s_drv = WalkStats::default();
        s_drv.reclaimable_bytes = drv_res.total_bytes;
        s_drv.file_count = drv_res.oem_infs.len() as u64;
        s_drv.sample_paths = drv_res.samples;
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_old_pnp_drivers",
            "深度优化与驱动",
            "冗余第三方驱动包 (DriverStore)",
            "分析并清理 DriverStore 中已被更新版本取代且未绑定任何现役/历史设备的旧版 OEM 驱动。",
            true,
            None,
            "清理调用 pnputil /delete-driver（不带 /force），系统本身会拦截任何仍在用驱动。",
            false,
            "安全移除旧驱动包",
            st_txt,
            false,
            s_drv,
            Vec::new(),
            CleanStrategy::DeletePnpDrivers {
                oem_infs: drv_res.oem_infs,
            },
            &mut on_rule_done,
        );
        report_step!("冗余第三方驱动包");
    }

    // 5.2 数据库空洞整理 (SQLite VACUUM)
    if want("app_sqlite_vacuum") {
        let sql_res = scan_sqlite_bloat(&app_data, &local_app_data);
        let blocker = find_running_blocker(&running, &["msedge.exe", "chrome.exe", "code.exe", "cursor.exe"]);
        let st_txt = format_scan_size(sql_res.estimated_bytes);
        let mut s_sql = WalkStats::default();
        s_sql.reclaimable_bytes = sql_res.estimated_bytes;
        s_sql.file_count = sql_res.paths.len() as u64;
        s_sql.sample_paths = sql_res.samples;
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "app_sqlite_vacuum",
            "深度优化与驱动",
            "数据库空洞整理 (SQLite VACUUM)",
            "压缩浏览器历史数据库与编辑器状态库中的空闲页和膨胀 WAL 日志（调用系统 winsqlite3）。",
            false,
            blocker,
            "无损碎片紧缩不删任何历史与设置；建议先关闭对应浏览器或编辑器后再清理。",
            false,
            "整理压缩数据库",
            st_txt,
            false,
            s_sql,
            sql_res.paths,
            CleanStrategy::SqliteVacuum,
            &mut on_rule_done,
        );
        report_step!("数据库空洞整理");
    }

    // 5.3 Windows.old 旧系统备份
    if want("win_windows_old") {
        let sys_drive_root = std::env::var_os("SystemDrive")
            .map(|s| PathBuf::from(format!("{}\\", s.to_string_lossy().trim_end_matches('\\'))))
            .unwrap_or_else(|| PathBuf::from(r"C:\"));
        let win_old = sys_drive_root.join("Windows.old");
        let mut p_wo = Vec::new();
        let mut s_wo = WalkStats::default();
        let st_txt = if win_old.is_dir() && !is_reparse_point(&win_old) {
            if is_elevated {
                s_wo = collect_tree_stats(&win_old, 0, None, 8, &mut p_wo);
                format_scan_size(s_wo.reclaimable_bytes)
            } else {
                "检测到目录（需管理员）".to_string()
            }
        } else {
            "未检测到".to_string()
        };
        push_dism_rule(
            &mut items,
            &mut seen_files,
            "win_windows_old",
            "深度优化与驱动",
            "Windows.old 旧系统备份",
            "清理大版本系统升级后遗留在系统盘根目录的历史 Windows 备份文件夹。",
            true,
            None,
            "清理后将无法再回退到上一版本 Windows。",
            false,
            "移入回收站",
            st_txt,
            false,
            s_wo,
            p_wo,
            CleanStrategy::RecyclePaths {
                recreate_dirs: Vec::new(),
            },
            &mut on_rule_done,
        );
        report_step!("Windows.old 旧系统备份");
    }

    let sys_drive = std::env::var_os("SystemDrive")
        .map(|s| PathBuf::from(format!("{}\\", s.to_string_lossy().trim_end_matches('\\'))))
        .unwrap_or_else(|| PathBuf::from(r"C:\"));

    on_progress(100, "选中项扫描完成");
    DiskCleanScanReport {
        items,
        recycle_bin: recycle,
        system_drive_free_bytes: drive_free_bytes(&sys_drive),
        scan_ms: start.elapsed().as_millis() as u64,
    }
}

// Shell recycling is deliberately separate from permanent deletion. No direct-delete fallback.
fn recycle_files_batch(
    files: &[ScannedFile],
    mut on_chunk: impl FnMut(u64, u64, u64),
) -> (u64, u64, u64) {
    use windows::{
        core::PCWSTR,
        Win32::{
            System::Com::{
                CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
                COINIT_APARTMENTTHREADED,
            },
            UI::Shell::{
                FileOperation, IFileOperation, IShellItem, SHCreateItemFromParsingName,
                FOFX_RECYCLEONDELETE, FOF_NO_UI, FOF_WANTNUKEWARNING,
            },
        },
    };
    if unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_err() {
        return (0, 0, files.len() as u64);
    }
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() }
        }
    }
    let _write_guard = ActiveWriteGuard::enter();
    let _apartment = Apartment;
    let (mut bytes, mut done, mut processed) = (0u64, 0u64, 0u64);
    for chunk in files.chunks(80) {
        if is_cancel_requested() {
            break;
        }
        let queue = || -> windows::core::Result<Vec<&ScannedFile>> {
            let operation: IFileOperation =
                unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)? };
            unsafe {
                operation
                    .SetOperationFlags(FOFX_RECYCLEONDELETE | FOF_NO_UI | FOF_WANTNUKEWARNING)?
            };
            let mut queued = Vec::new();
            for file in chunk {
                if !file.unchanged() {
                    continue;
                }
                let name = wide(&file.path.to_string_lossy());
                let item: windows::core::Result<IShellItem> =
                    unsafe { SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None) };
                if let Ok(item) = item {
                    if unsafe { operation.DeleteItem(&item, None) }.is_ok() {
                        queued.push(file);
                    }
                }
            }
            if !queued.is_empty() {
                // A batch can succeed partially. Never retry a path that might have been replaced.
                if let Err(err) = unsafe { operation.PerformOperations() } {
                    crate::maintenance::logger::warn(&format!(
                        "IFileOperation::PerformOperations returned error: {err}"
                    ));
                } else if unsafe { operation.GetAnyOperationsAborted() }
                    .is_ok_and(|aborted| aborted.as_bool())
                {
                    crate::maintenance::logger::warn(
                        "IFileOperation reported aborted recycle operations (locked, oversized, or cross-volume)",
                    );
                }
            }
            Ok(queued)
        };
        if let Ok(queued) = queue() {
            for file in queued {
                if matches!(file.path.try_exists(), Ok(false)) {
                    bytes = bytes.saturating_add(file.stamp.size);
                    done += 1;
                }
            }
        }
        processed += chunk.len() as u64;
        on_chunk(processed, done, bytes);
    }
    (bytes, done, files.len() as u64 - done)
}

fn delete_files_direct_batch(
    files: &[ScannedFile],
    mut on_chunk: impl FnMut(u64, u64, u64),
) -> (u64, u64, u64) {
    let _write_guard = ActiveWriteGuard::enter();
    let (mut bytes, mut done, mut processed) = (0u64, 0u64, 0u64);
    for chunk in files.chunks(80) {
        if is_cancel_requested() {
            break;
        }
        for file in chunk {
            if is_cancel_requested() {
                break;
            }
            if file.delete_if_unchanged() {
                bytes = bytes.saturating_add(file.stamp.size);
                done += 1;
            }
        }
        processed += chunk.len() as u64;
        on_chunk(processed, done, bytes);
    }
    (bytes, done, processed - done)
}

fn empty_recycle_bin_win32(drive_root: Option<&str>) -> Result<(), String> {
    use windows::{
        core::PCWSTR,
        Win32::UI::Shell::{
            SHEmptyRecycleBinW, SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI, SHERB_NOSOUND,
        },
    };
    let root = drive_root.map(wide);
    let name = root.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    unsafe {
        SHEmptyRecycleBinW(
            None,
            name,
            SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND,
        )
    }
    .map_err(|e| format!("清空回收站失败：{e}"))
}

pub fn parse_dism_recommend_cleanup(output: &str) -> bool {
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        if (lower.contains("component store cleanup recommended") || line.contains("组件存储清理"))
            && (lower.contains("yes") || line.contains("是"))
        {
            return true;
        }
    }
    false
}

#[derive(Default)]
struct WinsxsAnalysis {
    status_text: String,
    recommended: bool,
    repair_suggested: bool,
    reclaimable_bytes: u64,
    file_count: u64,
    note: String,
    sample_paths: Vec<String>,
}

#[derive(Debug, Default, PartialEq)]
pub struct DismAnalyzeInfo {
    pub recommended: bool,
    pub recommendation_known: bool,
    pub reclaimable_bytes: u64,
    pub reclaimable_packages: u64,
}

pub fn parse_dism_size_bytes(raw: &str) -> Option<u64> {
    let clean = raw.trim();
    let num_end = clean
        .find(|c: char| !c.is_ascii_digit() && c != '.' && c != ',')
        .unwrap_or(clean.len());
    let num_str: String = clean[..num_end].chars().filter(|&c| c != ',').collect();
    let val = num_str.parse::<f64>().ok()?;
    let unit = clean[num_end..].trim().to_ascii_uppercase();
    let mult = if unit.starts_with("GB") || unit.starts_with("GIB") {
        1024.0 * 1024.0 * 1024.0
    } else if unit.starts_with("MB") || unit.starts_with("MIB") {
        1024.0 * 1024.0
    } else if unit.starts_with("KB") || unit.starts_with("KIB") {
        1024.0
    } else {
        1.0
    };
    Some((val * mult).round().max(0.0) as u64)
}

pub fn parse_dism_analyze_report(output: &str) -> DismAnalyzeInfo {
    let mut info = DismAnalyzeInfo::default();
    info.recommended = parse_dism_recommend_cleanup(output);
    for line in output.lines() {
        let Some((lhs, rhs)) = line.split_once(':').or_else(|| line.split_once('：')) else {
            continue;
        };
        let key = lhs.trim().to_ascii_lowercase();
        let val = rhs.trim();
        if key.contains("component store cleanup recommended") || lhs.contains("组件存储清理")
        {
            info.recommendation_known = matches!(
                val.to_ascii_lowercase().as_str(),
                "yes" | "no" | "是" | "否"
            );
        } else if key.contains("backups and disabled features")
            || key.contains("cache and temporary data")
            || lhs.contains("备份与已禁用的功能")
            || lhs.contains("缓存与临时数据")
        {
            if let Some(b) = parse_dism_size_bytes(val) {
                info.reclaimable_bytes = info.reclaimable_bytes.saturating_add(b);
            }
        } else if key.contains("number of reclaimable packages") || lhs.contains("可回收的软件包数") {
            if let Ok(cnt) = val.split_whitespace().next().unwrap_or("0").parse::<u64>() {
                info.reclaimable_packages = cnt;
            }
        }
    }
    info
}

fn servicing_pending() -> bool {
    registry::hklm_key_exists(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending",
    ) || registry::hklm_key_exists(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\PackagesPending",
    )
}

fn component_corruption_flag() -> bool {
    registry::get_hklm_dword(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\SideBySide\CorruptionFlags",
        "Flags",
    )
    .unwrap_or(0)
        != 0
}

fn dism_path_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    [
        "scratch",
        "0x00000002",
        "0x00000003",
        "0x80070002",
        "0x80070003",
        "0x8007007b",
    ]
    .iter()
    .any(|code| lower.contains(code))
}

fn dism_hint(error: &str) -> &'static str {
    let lower = error.to_ascii_lowercase();
    if lower.contains("0x800f081f") || lower.contains("0x800f0906") {
        "找不到修复源，请检查 Windows 更新连接或使用匹配的系统安装源。"
    } else if lower.contains("0x800f0831")
        || lower.contains("0x80073712")
        || lower.contains("0x80070490")
    {
        "组件清单可能缺失，请先检查并修复组件存储。"
    } else if lower.contains("0x800f082f") {
        "有待完成的系统维护，请重启后再试。"
    } else if dism_path_error(&lower) {
        "系统文件或路径缺失，请检查 CBS 日志和系统临时目录。"
    } else {
        "请查看 Windows 的 DISM 和 CBS 日志。"
    }
}

fn classify_winsxs(
    result: Result<(String, bool), String>,
    pending: bool,
    corrupt: bool,
) -> WinsxsAnalysis {
    if pending || matches!(&result, Ok((_, true))) {
        return WinsxsAnalysis {
            status_text: "待重启".into(),
            note: "Windows 有尚未完成的维护，请重启后重新扫描。".into(),
            ..Default::default()
        };
    }
    match result {
        Err(error) => {
            let lower = error.to_ascii_lowercase();
            let repair = corrupt
                || ["0x800f0831", "0x800f081f", "0x80073712", "corrupt"]
                    .iter()
                    .any(|key| lower.contains(key));
            WinsxsAnalysis {
                status_text: if repair {
                    "建议修复"
                } else {
                    "分析失败"
                }
                .into(),
                note: format!("分析未完成。{} {error}", dism_hint(&error)),
                repair_suggested: repair,
                ..Default::default()
            }
        }
        Ok((out, _)) => {
            let parsed = parse_dism_analyze_report(&out);
            let count = parsed.reclaimable_packages;
            if corrupt {
                return WinsxsAnalysis {
                    status_text: "建议修复".into(),
                    note: "Windows 记录了组件存储异常。请先修复，再重新扫描。".into(),
                    repair_suggested: true,
                    ..Default::default()
                };
            }
            if !parsed.recommendation_known && count == 0 {
                return WinsxsAnalysis {
                    status_text: "分析不完整".into(),
                    note: "未识别到 DISM 的组件清理建议，请重新扫描。".into(),
                    ..Default::default()
                };
            }
            // Backups / disabled features and temporary data are overhead, not guaranteed savings.
            let recommended = parsed.recommended || count > 0;
            WinsxsAnalysis {
                status_text: if count > 0 {
                    format!("{count} 个旧包")
                } else if recommended { "建议清理".into() } else { "无需清理".into() },
                recommended,
                file_count: count,
                note: format!(
                    "DISM 报告备份、已禁用功能及缓存共 {}。实际可释放量取决于系统维护结果。仅调用组件清理，不重置更新基线。",
                    format_scan_size(parsed.reclaimable_bytes)
                ),
                ..Default::default()
            }
        }
    }
}

fn analyze_winsxs_state(sys_root: &Path, is_elevated: bool) -> WinsxsAnalysis {
    if !is_elevated {
        return WinsxsAnalysis {
            status_text: "需管理员分析".into(),
            note: "请以管理员身份运行后重新扫描组件存储。".into(),
            ..Default::default()
        };
    }
    if servicing_pending() {
        return classify_winsxs(Ok((String::new(), false)), true, false);
    }
    let mut result = run_dism_command_with_progress("/AnalyzeComponentStore", &[], |_| {});
    if result.as_ref().is_err_and(|e| dism_path_error(e)) {
        // Retry read-only analysis once with the existing system temp directory.
        let scratch = sys_root.join("Temp");
        if scratch.is_dir() && !is_reparse_point(&scratch) {
            let arg = format!("/ScratchDir:{}", scratch.display());
            let log = format!("/LogPath:{}", scratch.join("MagicDeck-DISM.log").display());
            result =
                run_dism_command_with_progress("/AnalyzeComponentStore", &[&arg, &log], |_| {});
        }
    }
    if let Err(error) = &result {
        crate::maintenance::logger::warn(&format!("WinSxS AnalyzeComponentStore: {error}"));
    }
    classify_winsxs(result, servicing_pending(), component_corruption_flag())
}

fn collect_stale_old_updater_binaries(local_app_data: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let now = SystemTime::now();
    let mut candidate_dirs = Vec::new();
    if let Ok(rd) = fs::read_dir(local_app_data) {
        for ent in rd.flatten().take(200) {
            let p = ent.path();
            if !p.is_dir() || is_reparse_point(&p) {
                continue;
            }
            for sub in ["bin", "app"] {
                let s = p.join(sub);
                if s.is_dir() && !is_reparse_point(&s) {
                    candidate_dirs.push(s);
                }
            }
        }
    }
    let programs = local_app_data.join("Programs");
    if programs.is_dir() && !is_reparse_point(&programs) {
        if let Ok(rd) = fs::read_dir(&programs) {
            for ent in rd.flatten().take(80) {
                let p = ent.path();
                if p.is_dir() && !is_reparse_point(&p) {
                    candidate_dirs.push(p);
                }
            }
        }
    }
    for dir in candidate_dirs {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            if !p.is_file() || is_reparse_point(&p) || is_excluded_path(&p) {
                continue;
            }
            let name = ent.file_name().to_string_lossy().to_string();
            let nl = name.to_ascii_lowercase();
            if !nl.ends_with(".old") {
                continue;
            }
            let base_name = if let Some(idx) = nl.find(".exe.") {
                Some(&name[..idx + 4])
            } else if let Some(idx) = nl.find(".dll.") {
                Some(&name[..idx + 4])
            } else {
                None
            };
            let Some(base) = base_name else {
                continue;
            };
            if dir.join(base).is_file() {
                if let Ok(m) = fs::symlink_metadata(&p) {
                    if !is_recent_file(m.modified().ok(), now, MIN_AGE_SECS) {
                        out.push(p);
                    }
                }
            }
        }
    }
    out
}

#[derive(Clone, Debug)]
struct OemDriverEntry {
    oem_inf: String,
    original_name: String,
    date_ymd: (u32, u32, u32),
    version: Vec<u64>,
    version_raw: String,
}

#[derive(Default)]
struct OemDriverScanResult {
    oem_infs: Vec<String>,
    total_bytes: u64,
    samples: Vec<String>,
}

fn parse_pnputil_date_version(raw: &str) -> ((u32, u32, u32), Vec<u64>) {
    let mut parts = raw.split_whitespace();
    let p1 = parts.next().unwrap_or("");
    let p2 = parts.next().unwrap_or("");
    let (date_str, ver_str) = if p1.contains('/') {
        (p1, p2)
    } else if p2.contains('/') {
        (p2, p1)
    } else {
        ("", if !p1.is_empty() { p1 } else { p2 })
    };
    let d_nums: Vec<u32> = date_str.split('/').filter_map(|s| s.parse().ok()).collect();
    let date_ymd = if d_nums.len() == 3 {
        (d_nums[2], d_nums[0], d_nums[1])
    } else {
        (0, 0, 0)
    };
    let ver: Vec<u64> = ver_str.split('.').filter_map(|s| s.parse().ok()).collect();
    (date_ymd, ver)
}

fn select_stale_oem_infs(
    entries: &[OemDriverEntry],
    bound_infs: &HashSet<String>,
) -> Vec<OemDriverEntry> {
    let mut groups: HashMap<String, Vec<OemDriverEntry>> = HashMap::new();
    for e in entries {
        groups
            .entry(e.original_name.to_ascii_lowercase())
            .or_default()
            .push(e.clone());
    }
    let mut stale = Vec::new();
    for (_orig, mut list) in groups {
        if list.len() <= 1 {
            continue;
        }
        list.sort_by(|a, b| {
            b.date_ymd
                .cmp(&a.date_ymd)
                .then_with(|| compare_version_parts(&b.version, &a.version))
                .then_with(|| b.oem_inf.cmp(&a.oem_inf))
        });
        for candidate in list.into_iter().skip(1) {
            if !bound_infs.contains(&candidate.oem_inf.to_ascii_lowercase()) {
                stale.push(candidate);
            }
        }
    }
    stale
}

fn scan_stale_oem_drivers(sys_root: &Path) -> OemDriverScanResult {
    let Ok(drv_out) = Command::new("pnputil.exe")
        .args(["/enum-drivers"])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return OemDriverScanResult::default();
    };
    if !drv_out.status.success() {
        return OemDriverScanResult::default();
    }
    let drv_text = decode_windows_bytes(&drv_out.stdout);
    let mut entries = Vec::new();
    let mut cur_oem = None;
    let mut cur_orig = None;
    let mut cur_ver = None;
    let mut flush_entry = |oem: &mut Option<String>, orig: &mut Option<String>, ver: &mut Option<String>| {
        if let (Some(o), Some(r), Some(v)) = (oem.take(), orig.take(), ver.take()) {
            let (date_ymd, version) = parse_pnputil_date_version(&v);
            entries.push(OemDriverEntry {
                oem_inf: o.to_ascii_lowercase(),
                original_name: r.to_ascii_lowercase(),
                date_ymd,
                version,
                version_raw: v,
            });
        } else {
            *oem = None;
            *orig = None;
            *ver = None;
        }
    };

    for line in drv_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush_entry(&mut cur_oem, &mut cur_orig, &mut cur_ver);
            continue;
        }
        let Some((k, v)) = trimmed.split_once(':').or_else(|| trimmed.split_once('：')) else {
            continue;
        };
        let kl = k.trim().to_ascii_lowercase();
        let val = v.trim().to_string();
        if kl.contains("published") || k.contains("发布名称") {
            cur_oem = Some(val);
        } else if kl.contains("original") || k.contains("原始名称") {
            cur_orig = Some(val);
        } else if (kl.contains("driver version") || k.contains("驱动程序版本")) && !kl.contains("whcp") {
            cur_ver = Some(val);
        }
    }
    flush_entry(&mut cur_oem, &mut cur_orig, &mut cur_ver);

    let mut bound_infs = HashSet::new();
    if let Ok(dev_out) = Command::new("pnputil.exe")
        .args(["/enum-devices", "/drivers"])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        if !dev_out.status.success() {
            return OemDriverScanResult::default();
        }
        let dev_text = decode_windows_bytes(&dev_out.stdout);
        for line in dev_text.lines() {
            let lower = line.to_ascii_lowercase();
            if lower.contains("oem") && lower.contains(".inf") {
                for tok in lower.split_whitespace() {
                    let c = tok.trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '.');
                    if c.starts_with("oem")
                        && c.ends_with(".inf")
                        && c.len() > 7
                        && c[3..c.len() - 4].bytes().all(|b| b.is_ascii_digit())
                    {
                        bound_infs.insert(c.to_string());
                    }
                }
            }
        }
    } else {
        return OemDriverScanResult::default();
    }
    if bound_infs.is_empty() {
        return OemDriverScanResult::default();
    }

    let stale = select_stale_oem_infs(&entries, &bound_infs);
    let repo_root = sys_root.join(r"System32\DriverStore\FileRepository");
    let mut out = OemDriverScanResult::default();
    for item in stale {
        let reg_path = format!(r"SYSTEM\DriverDatabase\DriverInfFiles\{}", item.oem_inf);
        let mut pkg_bytes = 0u64;
        if let Some(active_folder) = registry::get_hklm_string(&reg_path, "Active") {
            let pkg_dir = repo_root.join(active_folder.trim());
            if pkg_dir.is_dir() && !is_reparse_point(&pkg_dir) {
                pkg_bytes = dir_bytes_quick(&pkg_dir, 3);
            }
        }
        out.total_bytes = out.total_bytes.saturating_add(pkg_bytes);
        if out.samples.len() < 8 {
            out.samples.push(format!(
                "[{}] {} ({}, {})",
                format_scan_size(pkg_bytes),
                item.oem_inf,
                item.original_name,
                item.version_raw
            ));
        }
        out.oem_infs.push(item.oem_inf);
    }
    out
}

fn dir_bytes_quick(dir: &Path, max_depth: usize) -> u64 {
    let mut sum = 0u64;
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((cur, depth)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                continue;
            }
            if meta.is_dir() && depth < max_depth {
                stack.push((p, depth + 1));
            } else if meta.is_file() {
                sum = sum.saturating_add(meta.file_size());
            }
        }
    }
    sum
}

#[derive(Default)]
struct SqliteScanResult {
    paths: Vec<PathBuf>,
    estimated_bytes: u64,
    samples: Vec<String>,
}

fn estimate_sqlite_waste_bytes(db_path: &Path) -> Option<u64> {
    let mut f = fs::File::open(db_path).ok()?;
    let mut hdr = [0u8; 100];
    if f.read_exact(&mut hdr).is_err() || &hdr[..16] != b"SQLite format 3\0" {
        return None;
    }
    let raw_page = u16::from_be_bytes([hdr[16], hdr[17]]);
    let page_size = if raw_page == 1 { 65536u64 } else { u64::from(raw_page) };
    let freelist_pages = u64::from(u32::from_be_bytes([hdr[36], hdr[37], hdr[38], hdr[39]]));
    let mut waste = freelist_pages.saturating_mul(page_size);
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    if let Ok(wm) = fs::symlink_metadata(&wal_path) {
        waste = waste.saturating_add(wm.file_size());
    }
    Some(waste)
}

fn scan_sqlite_bloat(app_data: &Path, local_app_data: &Path) -> SqliteScanResult {
    let mut candidates = Vec::new();
    for browser_root in [
        local_app_data.join(r"Microsoft\Edge\User Data"),
        local_app_data.join(r"Google\Chrome\User Data"),
    ] {
        for prof in ["Default", "Profile 1", "Profile 2"] {
            for db_name in ["History", "Favicons", "Top Sites", "Shortcuts"] {
                let p = browser_root.join(prof).join(db_name);
                if p.is_file() {
                    candidates.push(p);
                }
            }
        }
    }
    for ide in ["Code", "Cursor", "Antigravity", "Windsurf"] {
        let p = app_data.join(ide).join(r"User\globalStorage\state.vscdb");
        if p.is_file() {
            candidates.push(p);
        }
    }
    let mut res = SqliteScanResult::default();
    let mut scored = Vec::new();
    for db in candidates {
        if let Some(waste) = estimate_sqlite_waste_bytes(&db) {
            if waste >= 64 * 1024 {
                res.estimated_bytes = res.estimated_bytes.saturating_add(waste);
                scored.push((waste, db.clone()));
                res.paths.push(db);
            }
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    res.samples = scored
        .into_iter()
        .take(8)
        .map(|(w, p)| format!("[可压 ~{}] {}", format_scan_size(w), p.display()))
        .collect();
    res
}

fn run_sqlite_vacuum_batch(
    files: &[ScannedFile],
    mut on_step: impl FnMut(u64, u64, u64),
) -> (u64, u64, u64) {
    type SqliteOpenV2 = unsafe extern "C" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
    type SqliteExec = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_void, *mut c_void, *mut *mut c_char) -> c_int;
    type SqliteClose = unsafe extern "C" fn(*mut c_void) -> c_int;
    type SqliteFree = unsafe extern "C" fn(*mut c_void);

    let _write_guard = ActiveWriteGuard::enter();
    struct LibGuard(*mut c_void);
    impl Drop for LibGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = FreeLibrary(self.0);
                }
            }
        }
    }

    let hmod = unsafe { LoadLibraryExW(w!("winsqlite3.dll"), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if hmod.is_null() {
        return (0, 0, files.len() as u64);
    }
    let _lib_guard = LibGuard(hmod);
    let (open_v2, exec_fn, close_fn, free_fn): (
        SqliteOpenV2,
        SqliteExec,
        SqliteClose,
        Option<SqliteFree>,
    ) = unsafe {
        let Some(f_open) = GetProcAddress(hmod, c"sqlite3_open_v2".as_ptr().cast()) else {
            return (0, 0, files.len() as u64);
        };
        let Some(f_exec) = GetProcAddress(hmod, c"sqlite3_exec".as_ptr().cast()) else {
            return (0, 0, files.len() as u64);
        };
        let Some(f_close) = GetProcAddress(hmod, c"sqlite3_close".as_ptr().cast()) else {
            return (0, 0, files.len() as u64);
        };
        let f_free = GetProcAddress(hmod, c"sqlite3_free".as_ptr().cast()).map(|f| std::mem::transmute(f));
        (
            std::mem::transmute(f_open),
            std::mem::transmute(f_exec),
            std::mem::transmute(f_close),
            f_free,
        )
    };

    const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
    let sql = c"PRAGMA busy_timeout = 3000; PRAGMA wal_checkpoint(TRUNCATE); VACUUM;";
    let db_total_bytes = |p: &Path| -> u64 {
        let base = fs::symlink_metadata(p).map(|m| m.file_size()).unwrap_or(0);
        let wal = fs::symlink_metadata(PathBuf::from(format!("{}-wal", p.display())))
            .map(|m| m.file_size())
            .unwrap_or(0);
        base.saturating_add(wal)
    };

    let mut saved_bytes = 0u64;
    let mut compacted = 0u64;
    let mut skipped = 0u64;
    for (idx, file) in files.iter().enumerate() {
        if is_cancel_requested() {
            skipped += (files.len() - idx) as u64;
            break;
        }
        let p = &file.path;
        if !file.unchanged() || estimate_sqlite_waste_bytes(p).is_none() {
            skipped += 1;
            on_step((idx + 1) as u64, compacted, saved_bytes);
            continue;
        }
        let Ok(c_path) = CString::new(p.to_string_lossy().as_bytes()) else {
            skipped += 1;
            on_step((idx + 1) as u64, compacted, saved_bytes);
            continue;
        };
        let before = db_total_bytes(p);
        let mut db: *mut c_void = null_mut();
        let rc = unsafe { open_v2(c_path.as_ptr(), &raw mut db, SQLITE_OPEN_READWRITE, null()) };
        if rc != 0 || db.is_null() {
            if !db.is_null() {
                unsafe { let _ = close_fn(db); }
            }
            skipped += 1;
            on_step((idx + 1) as u64, compacted, saved_bytes);
            continue;
        }
        let mut err_ptr: *mut c_char = null_mut();
        let erc = unsafe { exec_fn(db, sql.as_ptr(), null(), null_mut(), &raw mut err_ptr) };
        if !err_ptr.is_null() {
            if let Some(ff) = free_fn {
                unsafe { ff(err_ptr.cast()); }
            }
        }
        unsafe { let _ = close_fn(db); }
        if erc == 0 {
            let after = db_total_bytes(p);
            saved_bytes = saved_bytes.saturating_add(before.saturating_sub(after));
            compacted += 1;
        } else {
            skipped += 1;
        }
        on_step((idx + 1) as u64, compacted, saved_bytes);
    }
    (saved_bytes, compacted, skipped)
}

fn delete_pnp_drivers_batch(
    oem_infs: &[String],
    mut on_step: impl FnMut(u64, u64),
) -> (u64, u64) {
    let mut deleted = 0u64;
    let mut skipped = 0u64;
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let still_stale = scan_stale_oem_drivers(&root).oem_infs;
    for (idx, oem) in oem_infs.iter().enumerate() {
        if !still_stale.contains(oem) {
            skipped += 1;
            on_step((idx + 1) as u64, deleted);
            continue;
        }
        let out = Command::new("pnputil.exe")
            .args(["/delete-driver", oem])
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match out {
            Ok(res) if res.status.success() => deleted += 1,
            _ => skipped += 1,
        }
        on_step((idx + 1) as u64, deleted);
    }
    (deleted, skipped)
}

pub fn space_analysis_targets() -> Vec<(String, String)> {
    let mut list = Vec::new();
    for root in fixed_drive_roots() {
        let s = root.to_string_lossy().to_string();
        let letter = s.chars().next().unwrap_or('C');
        let label = if letter.eq_ignore_ascii_case(&'C') {
            format!("系统盘 ({letter}:)")
        } else {
            format!("数据盘 ({letter}:)")
        };
        list.push((s, label));
    }
    if let Some(up) = std::env::var_os("USERPROFILE") {
        let p = PathBuf::from(up);
        if p.is_dir() {
            list.push((p.to_string_lossy().to_string(), "用户目录".to_string()));
        }
    }
    list
}

pub fn query_system_footprint(target_root: &Path) -> SystemFootprint {
    let drive_root = {
        let s = target_root.to_string_lossy();
        if s.len() >= 2 && s.as_bytes()[1] == b':' {
            PathBuf::from(format!("{}:\\", s.chars().next().unwrap_or('C')))
        } else {
            PathBuf::from(r"C:\")
        }
    };
    let mut avail = 0u64;
    let mut total = 0u64;
    let mut free = 0u64;
    unsafe {
        let _ = GetDiskFreeSpaceExW(
            wide(&drive_root.to_string_lossy()).as_ptr(),
            &raw mut avail,
            &raw mut total,
            &raw mut free,
        );
    }
    let sys_drive = std::env::var_os("SystemDrive")
        .map(|s| PathBuf::from(format!("{}\\", s.to_string_lossy().trim_end_matches('\\'))))
        .unwrap_or_else(|| PathBuf::from(r"C:\"));
    let hiberfil_bytes = fs::symlink_metadata(sys_drive.join("hiberfil.sys"))
        .map(|m| m.file_size())
        .unwrap_or(0);
    let pagefile_bytes = fs::symlink_metadata(sys_drive.join("pagefile.sys"))
        .map(|m| m.file_size())
        .unwrap_or(0);
    let mut compact_os_enabled = None;
    let mut compact_os_note = "未知".to_string();
    if let Ok(out) = Command::new("compact.exe")
        .args(["/CompactOS:query"])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        let txt = decode_windows_bytes(&out.stdout);
        let tl = txt.to_ascii_lowercase();
        if tl.contains("is not in the compact state") || txt.contains("未处于压缩状态") {
            compact_os_enabled = Some(false);
            compact_os_note = "未压缩".to_string();
        } else if tl.contains("is in the compact state") || txt.contains("处于压缩状态") {
            compact_os_enabled = Some(true);
            compact_os_note = "已启用 CompactOS".to_string();
        }
    }
    let winsxs_corrupt = registry::get_hklm_dword(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\SideBySide\CorruptionFlags",
        "Flags",
    )
    .unwrap_or(0)
        != 0;
    SystemFootprint {
        target_root: target_root.to_string_lossy().to_string(),
        total_bytes: total,
        free_bytes: avail,
        recycle_bin_bytes: scan_recycle_bin().total_bytes,
        hiberfil_bytes,
        pagefile_bytes,
        compact_os_enabled,
        compact_os_note,
        winsxs_corrupt,
    }
}

/// Parallel `dua-cli`-style space analyzer returning Top-15 subdirectories and Top-20 largest files.
pub fn analyze_disk_space_with_progress(
    target_root: &Path,
    mut on_progress: impl FnMut(u8, &str),
) -> DiskSpaceAnalysisReport {
    clear_cancel();
    let start = Instant::now();
    on_progress(5, &format!("正在准备分析 {} ...", target_root.display()));
    let footprint = query_system_footprint(target_root);
    let Some((resolved_root, _)) = resolve_safe_scan_root_allow_drive(target_root) else {
        on_progress(100, "目标路径不可访问");
        return DiskSpaceAnalysisReport {
            target_root: target_root.to_string_lossy().to_string(),
            footprint,
            ..Default::default()
        };
    };

    let mut top_buckets: Vec<(PathBuf, String)> = Vec::new();
    let mut root_files: Vec<(u64, PathBuf)> = Vec::new();
    let mut root_direct_bytes = 0u64;
    let mut root_direct_files = 0u64;

    if let Ok(rd) = fs::read_dir(&resolved_root) {
        for ent in rd.flatten() {
            let p = ent.path();
            let name = ent.file_name().to_string_lossy().to_string();
            let nl = name.to_ascii_lowercase();
            if nl == "$recycle.bin" || nl == "system volume information" {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                continue;
            }
            if meta.is_dir() {
                top_buckets.push((p, name));
            } else if meta.is_file() {
                let sz = meta.file_size();
                root_direct_bytes = root_direct_bytes.saturating_add(sz);
                root_direct_files += 1;
                if sz >= 10 * 1024 * 1024 {
                    root_files.push((sz, p));
                }
            }
        }
    }

    let total_buckets = top_buckets.len().max(1);
    let done_cnt = AtomicU64::new(0);
    let next_idx = AtomicU64::new(0);
    let mut bucket_results: Vec<(String, PathBuf, u64, u64, BinaryHeap<Reverse<(u64, String)>>)> =
        Vec::with_capacity(top_buckets.len());
    let results_mutex = Mutex::new(&mut bucket_results);
    let buckets_ref = &top_buckets;
    let done_ref = &done_cnt;
    let next_ref = &next_idx;
    let mutex_ref = &results_mutex;

    std::thread::scope(|scope| {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 6))
            .unwrap_or(4);
        for _ in 0..workers {
            scope.spawn(move || {
                loop {
                    if is_cancel_requested() {
                        break;
                    }
                    let i = next_ref.fetch_add(1, Ordering::Relaxed) as usize;
                    if i >= buckets_ref.len() {
                        break;
                    }
                    let (ref dir_path, ref name) = buckets_ref[i];
                    let (bytes, files, top_f) = scan_subtree_fast(dir_path, 40_000, 14);
                    if let Ok(mut guard) = mutex_ref.lock() {
                        guard.push((name.clone(), dir_path.clone(), bytes, files, top_f));
                    }
                    done_ref.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        while !is_cancel_requested() && (done_cnt.load(Ordering::Relaxed) as usize) < top_buckets.len() {
            let cur = done_cnt.load(Ordering::Relaxed) as usize;
            let pct = (10 + (cur * 82) / total_buckets).clamp(10, 92) as u8;
            on_progress(pct, &format!("正在并发统计大目录与文件 ({cur}/{total_buckets})..."));
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
    });

    on_progress(95, "正在汇总 Top 大目录与大文件...");
    let mut total_scanned_bytes = root_direct_bytes;
    let mut total_scanned_files = root_direct_files;
    let mut all_top_files: BinaryHeap<Reverse<(u64, String)>> = BinaryHeap::new();
    for (sz, p) in root_files {
        push_top_file(&mut all_top_files, sz, &p.to_string_lossy(), 20);
    }

    let mut dir_entries = Vec::new();
    for (name, path, bytes, files, sub_top) in bucket_results {
        total_scanned_bytes = total_scanned_bytes.saturating_add(bytes);
        total_scanned_files = total_scanned_files.saturating_add(files);
        for Reverse((sz, fp)) in sub_top {
            push_top_file(&mut all_top_files, sz, &fp, 20);
        }
        dir_entries.push((bytes, name, path));
    }

    let denom = total_scanned_bytes.max(1) as f64;
    dir_entries.sort_by(|a, b| b.0.cmp(&a.0));
    let top_dirs = dir_entries
        .into_iter()
        .take(15)
        .map(|(bytes, name, path)| SpaceHogEntry {
            path: path.to_string_lossy().to_string(),
            stamp: None,
            name,
            bytes,
            share_pct: ((bytes as f64 * 100.0) / denom) as f32,
        })
        .collect();

    let mut files_vec: Vec<(u64, String)> = all_top_files.into_iter().map(|Reverse(x)| x).collect();
    files_vec.sort_by(|a, b| b.0.cmp(&a.0));
    let top_files = files_vec
        .into_iter()
        .take(20)
        .map(|(bytes, path)| {
            let name = Path::new(&path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&path)
                .to_string();
            let stamp = file_stamp(Path::new(&path))
                .and_then(|(s, links)| (links == 1 && s.size == bytes).then_some(s));
            SpaceHogEntry {
                path,
                stamp,
                name,
                bytes,
                share_pct: ((bytes as f64 * 100.0) / denom) as f32,
            }
        })
        .collect();

    on_progress(100, "空间分析完成");
    DiskSpaceAnalysisReport {
        target_root: resolved_root.to_string_lossy().to_string(),
        scanned_bytes: total_scanned_bytes,
        scanned_files: total_scanned_files,
        scan_ms: start.elapsed().as_millis() as u64,
        footprint,
        top_dirs,
        top_files,
    }
}

fn resolve_safe_scan_root_allow_drive(path: &Path) -> Option<(PathBuf, bool)> {
    if !path.exists() {
        return None;
    }
    let was_j = is_reparse_point(path);
    if !was_j {
        return path.is_dir().then(|| (path.to_path_buf(), false));
    }
    resolve_safe_scan_root(path)
}

fn push_top_file(heap: &mut BinaryHeap<Reverse<(u64, String)>>, sz: u64, path: &str, max_len: usize) {
    if heap.len() < max_len {
        heap.push(Reverse((sz, path.to_string())));
    } else if let Some(mut min_top) = heap.peek_mut() {
        if sz > min_top.0 .0 {
            *min_top = Reverse((sz, path.to_string()));
        }
    }
}

fn scan_subtree_fast(
    root: &Path,
    max_dirs: usize,
    max_depth: usize,
) -> (u64, u64, BinaryHeap<Reverse<(u64, String)>>) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut top = BinaryHeap::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if visited >= max_dirs || is_reparse_point(&dir) {
            continue;
        }
        visited += 1;
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                continue;
            }
            if meta.is_dir() && depth < max_depth {
                stack.push((p, depth + 1));
            } else if meta.is_file() {
                let sz = meta.file_size();
                bytes = bytes.saturating_add(sz);
                files += 1;
                if sz >= 10 * 1024 * 1024 {
                    push_top_file(&mut top, sz, &p.to_string_lossy(), 20);
                }
            }
        }
    }
    (bytes, files, top)
}

pub fn reveal_in_explorer(path: &str) -> Result<(), String> {
    let p = Path::new(path);
    if !p.exists() {
        return Err(format!("路径不存在: {path}"));
    }
    Command::new("explorer.exe")
        .arg(format!("/select,{path}"))
        .spawn()
        .map_err(|e| format!("打开资源管理器失败: {e}"))?;
    Ok(())
}

fn protected_space_path(p: &Path) -> bool {
    let lower = p.to_string_lossy().to_ascii_lowercase();
    is_excluded_path(p)
        || [
            r"\windows\",
            r"\program files\",
            r"\program files (x86)\",
            r"\programdata\",
            r"\$recycle.bin\",
            r"\system volume information\",
        ]
        .iter()
        .any(|fragment| lower.contains(fragment))
        || matches!(
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_ascii_lowercase())
                .as_deref(),
            Some("hiberfil.sys" | "pagefile.sys" | "swapfile.sys" | "ntuser.dat")
        )
}

pub fn recycle_analyzed_file(entry: &SpaceHogEntry) -> Result<u64, String> {
    let p = Path::new(&entry.path);
    let Some(stamp) = entry.stamp else {
        return Err("文件不可操作，请重新分析。".into());
    };
    let file = ScannedFile {
        path: p.to_path_buf(),
        stamp,
    };
    if protected_space_path(p) || !file.unchanged() {
        return Err("文件受保护或已变化，请重新分析。".into());
    }
    let (bytes, deleted, _skipped) = recycle_files_batch(&[file], |_, _, _| {});
    if deleted == 0 {
        return Err("文件正在被占用或无权移入回收站".into());
    }
    Ok(bytes)
}

fn parse_dism_percent_token(chunk: &str) -> Option<u8> {
    let pct_pos = chunk.rfind('%')?;
    let before = chunk[..pct_pos].trim_end();
    let num_start = before
        .rfind(|c: char| !c.is_ascii_digit() && c != '.')
        .map(|i| i + before[i..].chars().next().map_or(0, char::len_utf8))
        .unwrap_or(0);
    let val = before[num_start..].parse::<f64>().ok()?;
    Some(val.round().clamp(0.0, 100.0) as u8)
}

fn run_dism_command_with_progress(
    arg: &str,
    extra_args: &[&str],
    mut on_pct: impl FnMut(u8),
) -> Result<(String, bool), String> {
    let sys32 = std::env::var_os("SystemRoot")
        .map(|s| PathBuf::from(s).join(r"System32\Dism.exe"))
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\Dism.exe"));
    let mut cmd = Command::new(&sys32);
    cmd.args(["/English", "/Online", "/NoRestart", "/Cleanup-Image", arg]);
    if extra_args.is_empty() {
        if let Some(root) = sys32.parent().and_then(Path::parent) {
            let temp = root.join("Temp");
            if temp.is_dir() && !is_reparse_point(&temp) {
                if !root.join(r"Logs\DISM").is_dir() {
                    cmd.arg(format!(
                        "/LogPath:{}",
                        temp.join("MagicDeck-DISM.log").display()
                    ));
                }
                if arg != "/AnalyzeComponentStore" {
                    cmd.arg(format!("/ScratchDir:{}", temp.display()));
                }
            }
        }
    }
    if !extra_args.is_empty() {
        cmd.args(extra_args);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("启动 DISM 失败: {e}"))?;

    let err_handle = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut ebuf = Vec::new();
            let _ = stderr.read_to_end(&mut ebuf);
            ebuf
        })
    });

    let mut all_out = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        let mut buf = [0u8; 512];
        let mut line_acc = String::new();
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 {
                break;
            }
            all_out.extend_from_slice(&buf[..n]);
            let piece = decode_windows_bytes(&buf[..n]);
            for ch in piece.chars() {
                if ch == '\r' || ch == '\n' {
                    if let Some(p) = parse_dism_percent_token(&line_acc) {
                        on_pct(p);
                    }
                    line_acc.clear();
                } else {
                    line_acc.push(ch);
                    if ch == '%' {
                        if let Some(p) = parse_dism_percent_token(&line_acc) {
                            on_pct(p);
                        }
                    }
                }
            }
        }
    }
    let status = child.wait().map_err(|e| format!("等待 DISM 结束失败: {e}"))?;
    let err_bytes = err_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stdout_txt = decode_windows_bytes(&all_out);
    let stderr_txt = decode_windows_bytes(&err_bytes);
    let combined = if stderr_txt.trim().is_empty() {
        stdout_txt
    } else {
        format!("{stdout_txt}\n{stderr_txt}")
    };

    let code = status.code().unwrap_or(-1);
    if code == 0 || code == 3010 {
        return Ok((combined, code == 3010));
    }

    let detail = combined
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && (l.starts_with("Error:") || l.contains("0x")))
        .take(3)
        .collect::<Vec<_>>()
        .join(" | ");
    let snippet = if !detail.is_empty() {
        detail
    } else {
        combined.trim().chars().take(180).collect::<String>()
    };
    Err(format!("退出码 {code} (0x{:08X}): {snippet}", code as u32))
}

fn run_dism_command(arg: &str) -> Result<String, String> {
    let (txt, _) = run_dism_command_with_progress(arg, &[], |_| {})?;
    Ok(txt)
}

fn windows_update_idle() -> bool {
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
        SERVICE_QUERY_STATUS, SERVICE_STATUS, SERVICE_STOPPED,
    };
    unsafe {
        let scm = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return false;
        }
        let service = OpenServiceW(scm, w!("wuauserv"), SERVICE_QUERY_STATUS);
        CloseServiceHandle(scm);
        if service.is_null() {
            return false;
        }
        let mut status = std::mem::zeroed::<SERVICE_STATUS>();
        let ok = QueryServiceStatus(service, &mut status);
        CloseServiceHandle(service);
        ok != 0 && status.dwCurrentState == SERVICE_STOPPED
    }
}

fn validate_selection(selected: &[Arc<ScannedRuleTargets>], elevated: bool) -> Result<(), String> {
    if selected.is_empty() {
        return Err("没有可执行的扫描结果，请重新扫描".into());
    }
    if selected.iter().any(|t| t.requires_admin) && !elevated {
        return Err("所选系统清理项目需要管理员权限".into());
    }
    if selected.len() > 1
        && selected
            .iter()
            .any(|t| matches!(t.strategy, CleanStrategy::EmptyRecycleBin { .. }))
    {
        return Err("清空回收站需要单独执行".into());
    }
    Ok(())
}

pub fn execute_disk_cleanup(
    cmd: &DiskCleanExecuteCmd,
    is_elevated: bool,
) -> Result<DiskCleanExecuteResult, String> {
    execute_disk_cleanup_with_progress(cmd, is_elevated, |_, _| {})
}

pub fn execute_disk_cleanup_with_progress(
    cmd: &DiskCleanExecuteCmd,
    is_elevated: bool,
    mut on_progress: impl FnMut(u8, &str),
) -> Result<DiskCleanExecuteResult, String> {
    clear_cancel();
    let _write_guard = ActiveWriteGuard::enter();
    let sys_drive = std::env::var_os("SystemDrive")
        .map(|s| PathBuf::from(format!("{}\\", s.to_string_lossy().trim_end_matches('\\'))))
        .unwrap_or_else(|| PathBuf::from(r"C:\"));
    let free_before = drive_free_bytes(&sys_drive);

    match cmd.op.as_str() {
        "clean_selected" => {
            let selected = &cmd.targets;
            validate_selection(selected, is_elevated)?;
            let mut total_recycled = 0u64;
            let mut total_deleted = 0u64;
            let mut total_skipped = 0u64;
            let mut outcomes = Vec::new();
            let mut warnings = Vec::new();
            let mut restart = false;
            let mut completed = 0usize;
            let mut maintenance = 0u64;

            let rule_weights: Vec<u64> = selected
                .iter()
                .map(|t| match &t.strategy {
                    CleanStrategy::DismComponentCleanup { .. } => 200,
                    CleanStrategy::DeletePnpDrivers { oem_infs } => {
                        (oem_infs.len() as u64 * 10).max(20)
                    }
                    CleanStrategy::SqliteVacuum => (t.files.len() as u64 * 8).max(15),
                    CleanStrategy::EmptyRecycleBin { .. } => 20,
                    CleanStrategy::RecyclePaths { .. } => (t.files.len() as u64).max(10),
                })
                .collect();
            let weight_sum: u64 = rule_weights.iter().sum::<u64>().max(1);
            let mut acc_weight = 0u64;

            for (idx, target) in selected.iter().enumerate() {
                if is_cancel_requested() {
                    warnings.push("已取消剩余清理项".into());
                    break;
                }
                let w = rule_weights[idx];
                let slice_start = 5u64 + (acc_weight * 90) / weight_sum;
                let slice_end = 5u64 + ((acc_weight + w) * 90) / weight_sum;
                on_progress(
                    slice_start.clamp(5, 95) as u8,
                    &format!("正在清理：{}", target.title),
                );
                let title = target.title.clone();
                let result: Result<(u64, u64, u64), String> = match &target.strategy {
                    CleanStrategy::RecyclePaths { .. }
                        if target.id == "win_update_dl" && !windows_update_idle() =>
                    {
                        Err("更新服务正在运行或状态未知，已跳过".into())
                    }
                    CleanStrategy::RecyclePaths { recreate_dirs } => {
                        let total_paths = target.files.len().max(1) as u64;
                        let step_cb = |done_cnt: u64, del: u64, bytes: u64| {
                            let inner_pct = slice_start
                                + ((done_cnt.min(total_paths) * (slice_end - slice_start))
                                    / total_paths);
                            let verb = if cmd.use_recycle_bin { "移入回收站" } else { "永久删除" };
                            let msg = format!(
                                "正在清理：{title}（已{verb} {del} 个，约 {}）",
                                format_scan_size(bytes)
                            );
                            on_progress(inner_pct.clamp(5, 95) as u8, &msg);
                        };
                        let (r, d, s) = if cmd.use_recycle_bin {
                            recycle_files_batch(&target.files, step_cb)
                        } else {
                            delete_files_direct_batch(&target.files, step_cb)
                        };
                        if d > 0 {
                            for dir in recreate_dirs {
                                if !dir.exists() && !is_excluded_path(dir) {
                                    let _ = fs::create_dir_all(dir);
                                }
                            }
                        }
                        Ok((r, d, s))
                    }
                    CleanStrategy::EmptyRecycleBin { preview } => {
                        let current = scan_recycle_bin();
                        if current.drives.is_empty()
                            || current.per_drive != preview.per_drive
                            || current.total_bytes != preview.total_bytes
                            || current.total_items != preview.total_items
                        {
                            Err("回收站内容已变化，请重新扫描".into())
                        } else {
                            preview
                                .drives
                                .iter()
                                .try_for_each(|drive| empty_recycle_bin_win32(Some(drive)))
                                .map(|_| (0, 0, 0))
                        }
                    }
                    CleanStrategy::DismComponentCleanup { .. } => {
                        if servicing_pending() {
                            Err("系统更新待重启，请重启后重新扫描".into())
                        } else if component_corruption_flag() {
                            Err("组件存储异常，请先修复并重新扫描".into())
                        } else {
                            run_dism_command_with_progress("/StartComponentCleanup", &[], |dp| {
                                let pct =
                                    slice_start + u64::from(dp) * (slice_end - slice_start) / 100;
                                on_progress(
                                    pct as u8,
                                    &format!("正在维护 WinSxS 组件存储 ({dp}%)…"),
                                );
                            })
                            .map(|(_, pending)| {
                                restart = pending;
                                (0, 0, 0)
                            })
                            .map_err(|e| {
                                crate::maintenance::logger::warn(&format!(
                                    "WinSxS StartComponentCleanup: {e}"
                                ));
                                format!("{} {e}", dism_hint(&e))
                            })
                        }
                    }
                    CleanStrategy::DeletePnpDrivers { oem_infs } => {
                        let total_infs = oem_infs.len().max(1) as u64;
                        let (d, s) = delete_pnp_drivers_batch(oem_infs, |done_cnt, del| {
                            let inner_pct = slice_start
                                + ((done_cnt.min(total_infs) * (slice_end - slice_start))
                                    / total_infs);
                            on_progress(
                                inner_pct.clamp(5, 95) as u8,
                                &format!("正在移除旧 OEM 驱动包 ({del}/{total_infs})..."),
                            );
                        });
                        Ok((0, d, s))
                    }
                    CleanStrategy::SqliteVacuum
                        if find_running_blocker(
                            &running_process_names(),
                            &[
                                "msedge.exe",
                                "chrome.exe",
                                "code.exe",
                                "cursor.exe",
                                "antigravity.exe",
                                "windsurf.exe",
                            ],
                        )
                        .is_some() =>
                    {
                        Err("请先关闭浏览器和编辑器，再重新扫描".into())
                    }
                    CleanStrategy::SqliteVacuum => {
                        let total_dbs = target.files.len().max(1) as u64;
                        let (saved, done_dbs, skip_dbs) =
                            run_sqlite_vacuum_batch(&target.files, |done_cnt, ok_cnt, bytes| {
                                let inner_pct = slice_start
                                    + ((done_cnt.min(total_dbs) * (slice_end - slice_start))
                                        / total_dbs);
                                on_progress(
                                    inner_pct.clamp(5, 95) as u8,
                                    &format!(
                                        "正在整理数据库碎片 ({ok_cnt}/{total_dbs}，已压 {})...",
                                        format_scan_size(bytes)
                                    ),
                                );
                            });
                        Ok((saved, done_dbs, skip_dbs))
                    }
                };
                let status = match result {
                    Ok((bytes, done, skipped)) => {
                        total_skipped += skipped;
                        if matches!(target.strategy, CleanStrategy::RecyclePaths { .. }) {
                            total_recycled = total_recycled.saturating_add(bytes);
                            total_deleted += done;
                        } else if done > 0 || skipped == 0 {
                            maintenance += 1;
                        }
                        if skipped == 0 || done > 0 {
                            completed += 1;
                        }
                        if skipped > 0 {
                            format!("完成 {done} · 跳过 {skipped}")
                        } else if target.id == "win_winsxs" && restart {
                            "完成，待重启".into()
                        } else if done == 0 {
                            "已完成".into()
                        } else {
                            format!("已处理 {done} 项")
                        }
                    }
                    Err(reason) => {
                        warnings.push(format!("{title}：{reason}"));
                        "未执行或失败".into()
                    }
                };
                outcomes.push((target.id.clone(), status));
                acc_weight += w;
            }

            let free_after = drive_free_bytes(&sys_drive);
            let summary = if completed == 0 {
                "未完成清理"
            } else if warnings.is_empty() && total_skipped == 0 {
                "清理完成"
            } else {
                "部分完成"
            };
            on_progress(100, summary);
            let mut parts = vec![summary.to_string()];
            if total_deleted > 0 {
                let verb = if cmd.use_recycle_bin {
                    "移入回收站"
                } else {
                    "永久删除"
                };
                parts.push(format!(
                    "{verb} {total_deleted} 个文件（{}）",
                    format_scan_size(total_recycled)
                ));
            }
            if maintenance > 0 {
                parts.push(format!("完成 {maintenance} 项专项操作"));
            }
            if total_skipped > 0 {
                parts.push(format!("跳过 {total_skipped} 个占用、变更或不可访问的对象"));
            }
            if free_before > 0 && free_after > 0 {
                let sign = if free_after >= free_before {
                    "+"
                } else {
                    "−"
                };
                parts.push(format!(
                    "系统盘可用空间 {sign}{}",
                    format_scan_size(free_after.abs_diff(free_before))
                ));
            }
            if restart {
                parts.push("需重启".into());
            }
            parts.extend(warnings);
            Ok(DiskCleanExecuteResult {
                message: parts.join(" · "),
                outcomes,
                recycled_bytes: total_recycled,
                deleted_files: total_deleted,
                skipped_locked: total_skipped,
                free_bytes_before: free_before,
                free_bytes_after: free_after,
                recycle_bin: scan_recycle_bin(),
                dism_recommended: None,
            })
        }
        "empty_recycle_bin" => {
            empty_recycle_bin_win32(cmd.drive_root.as_deref())?;
            let free_after = drive_free_bytes(&sys_drive);
            Ok(DiskCleanExecuteResult {
                message: "已清空回收站。".into(),
                outcomes: Vec::new(),
                recycled_bytes: 0,
                deleted_files: 0,
                skipped_locked: 0,
                free_bytes_before: free_before,
                free_bytes_after: free_after,
                recycle_bin: scan_recycle_bin(),
                dism_recommended: None,
            })
        }
        "dism_analyze" => {
            if !is_elevated {
                return Err("分析 Windows 组件存储 (DISM) 需要管理员权限".into());
            }
            let out = run_dism_command("/AnalyzeComponentStore")?;
            let rec = parse_dism_recommend_cleanup(&out);
            Ok(DiskCleanExecuteResult {
                message: if rec {
                    "DISM 分析完成：系统建议执行组件存储清理 (StartComponentCleanup) 以释放历史更新冗余。".into()
                } else {
                    "DISM 分析完成：当前 WinSxS 组件存储无需清理。".into()
                },
                outcomes: Vec::new(),
                recycled_bytes: 0,
                deleted_files: 0,
                skipped_locked: 0,
                free_bytes_before: free_before,
                free_bytes_after: drive_free_bytes(&sys_drive),
                recycle_bin: scan_recycle_bin(),
                dism_recommended: Some(rec),
            })
        }
        "dism_cleanup" => {
            if !is_elevated {
                return Err("清理 Windows 组件存储 (DISM) 需要管理员权限".into());
            }
            let _ = run_dism_command("/StartComponentCleanup")?;
            let free_after = drive_free_bytes(&sys_drive);
            Ok(DiskCleanExecuteResult {
                message: format!(
                    "系统组件存储清理完成，系统盘可用空间净增 {:.1} MiB。",
                    free_after.saturating_sub(free_before) as f64 / (1024.0 * 1024.0)
                ),
                outcomes: Vec::new(),
                recycled_bytes: 0,
                deleted_files: 0,
                skipped_locked: 0,
                free_bytes_before: free_before,
                free_bytes_after: free_after,
                recycle_bin: scan_recycle_bin(),
                dism_recommended: Some(false),
            })
        }
        "dism_restore_health" => {
            if !is_elevated {
                return Err("修复 Windows 组件存储 (DISM /RestoreHealth) 需要管理员权限".into());
            }
            if servicing_pending() {
                return Err("Windows 有待完成的维护，重启后再修复组件存储".into());
            }
            on_progress(5, "正在执行 DISM /RestoreHealth 修复组件存储...");
            let (_txt, reboot_needed) =
                run_dism_command_with_progress("/RestoreHealth", &[], |dp| {
                    on_progress(
                        dp.clamp(5, 95),
                        &format!("正在修复 Windows 组件存储 ({dp}%)..."),
                    );
                })
                .map_err(|e| format!("修复未完成。{} {e}", dism_hint(&e)))?;
            on_progress(100, "组件存储修复完成");
            Ok(DiskCleanExecuteResult {
                message: if reboot_needed {
                    "DISM 组件存储修复完成（建议重启电脑后再次扫描 WinSxS）。".into()
                } else {
                    "DISM 组件存储修复成功！请点击“扫描选中项”重新检测 WinSxS。".into()
                },
                outcomes: Vec::new(),
                recycled_bytes: 0,
                deleted_files: 0,
                skipped_locked: 0,
                free_bytes_before: free_before,
                free_bytes_after: drive_free_bytes(&sys_drive),
                recycle_bin: scan_recycle_bin(),
                dism_recommended: None,
            })
        }
        other => Err(format!("无效清理操作: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_root(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "md_{label}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        root
    }

    fn fixture_file(root: &Path, sub: &str, days: u64) -> PathBuf {
        let path = root.join(sub);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = fs::File::create_new(&path).unwrap();
        file.set_len(12).unwrap();
        file.set_modified(SystemTime::now() - std::time::Duration::from_secs(days * 86400))
            .unwrap();
        path
    }

    #[test]
    fn new_cache_rules_restrict_profiles_file_types_and_age() {
        let root = fixture_root("extra");
        let firefox = fixture_file(&root, r"Mozilla\Firefox\Profiles\work\cache2\entries\a", 1);
        fixture_file(&root, r"Mozilla\Firefox\Profiles\work\cookies.sqlite", 10);
        fixture_file(&root, r"Mozilla\Firefox\Profiles\work\cache2\fresh.tmp", 0);
        let code = fixture_file(&root, r"Codex\Code Cache\js\old", 2);
        fixture_file(&root, r"Codex\IndexedDB\private", 2);
        fixture_file(&root, r"Codex\Local Storage\private", 2);
        fixture_file(&root, r"Codex\Code Cache\user.lock", 2);
        let archive = fixture_file(&root, r".cargo\registry\cache\index\serde.crate", 35);
        fixture_file(&root, r".cargo\registry\cache\index\fresh.crate", 10);
        fixture_file(&root, r".cargo\registry\src\example\lib.rs", 40);
        fixture_file(&root, r".cargo\registry\cache\index\other.zip", 35);
        let adobe = fixture_file(&root, r"Adobe\Common\Media Cache Files\audio.pek", 60);
        fixture_file(&root, r"Adobe\Common\Media Cache Files\video.mov", 60);
        let web = fixture_file(&root, r"Quark\User Data\Profile 12\GPUCache\data_0", 2);
        fixture_file(&root, r"Quark\User Data\Profile backup\Cache\important", 2);
        for (id, expected) in [
            ("firefox_cache", firefox),
            ("ai_desktop", code),
            ("dev_cargo", archive),
            ("adobe_media", adobe),
            ("quark_cache", web),
        ] {
            assert_eq!(
                extra_cache_files(id, &root, &root, &root),
                [expected],
                "{id}"
            );
        }
        assert!(extra_cache_files("unknown", &root, &root, &root).is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn changed_files_and_expired_previews_are_not_executable() {
        let root = fixture_root("snapshot");
        let old = fixture_file(&root, "old.tmp", 2);
        let mut items = Vec::new();
        push_dism_rule(
            &mut items,
            &mut HashSet::new(),
            "demo",
            "demo",
            "demo",
            "demo",
            false,
            None,
            "",
            true,
            "",
            "0 B".into(),
            false,
            WalkStats::default(),
            vec![old.clone(), old.clone()],
            CleanStrategy::RecyclePaths {
                recreate_dirs: vec![],
            },
            &mut |_| {},
        );
        let item = &mut items[0];
        assert!(item.actionable(false));
        assert_eq!((item.file_count, item.reclaimable_bytes), (1, 12));
        let serialized = serde_json::to_string(&item).unwrap();
        let restored: CleanItemReport = serde_json::from_str(&serialized).unwrap();
        assert!(!restored.actionable(true));
        let files = &item.target.as_ref().unwrap().files;
        assert!(files[0].unchanged());
        fs::write(&old, b"edited outside scanner").unwrap();
        assert_eq!(delete_files_direct_batch(files, |_, _, _| {}), (0, 0, 1));
        assert_eq!(fs::read(&old).unwrap(), b"edited outside scanner");
        item.invalidate("需重扫");
        assert!(!item.actionable(true));
        assert!(item.sample_paths.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "Requires a local filesystem with permission to create NTFS hardlinks"]
    fn hardlink_preview_is_excluded_even_if_only_one_link_was_selected() {
        let root = fixture_root("hardlink");
        let linked = fixture_file(&root, "shared.tmp", 2);
        fs::hard_link(&linked, root.join("shared2.tmp")).unwrap();
        let mut items = Vec::new();
        push_dism_rule(
            &mut items,
            &mut HashSet::new(),
            "demo",
            "demo",
            "demo",
            "demo",
            false,
            None,
            "",
            true,
            "",
            "0 B".into(),
            false,
            WalkStats::default(),
            vec![linked.clone()],
            CleanStrategy::RecyclePaths {
                recreate_dirs: vec![],
            },
            &mut |_| {},
        );
        let item = &items[0];
        assert_eq!(
            (
                item.file_count,
                item.reclaimable_bytes,
                item.hardlink_skipped_bytes
            ),
            (0, 0, 12)
        );
        assert!(!item.actionable(true));
        assert!(linked.is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn permanent_mode_only_removes_the_unchanged_test_file() {
        let root = fixture_root("direct");
        let path = fixture_file(&root, "only-this-file.tmp", 2);
        let other = fixture_file(&root, "not-selected.tmp", 2);
        let (stamp, _) = file_stamp(&path).unwrap();
        let files = [ScannedFile {
            path: path.clone(),
            stamp,
        }];
        let open = fs::File::open(&path).unwrap();
        assert_eq!(delete_files_direct_batch(&files, |_, _, _| {}), (0, 0, 1));
        drop(open);
        assert_eq!(delete_files_direct_batch(&files, |_, _, _| {}), (12, 1, 0));
        assert!(!path.exists());
        assert!(other.is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dism_analysis_distinguishes_corruption_pending_no_work_and_unknown_output() {
        let err = "退出码 2 (0x00000002): Error: 2";
        assert!(dism_path_error(err));
        assert!(!dism_path_error("0x800f081f"));
        assert_eq!(parse_dism_percent_token("进度：42.6%"), Some(43));
        let broken = classify_winsxs(Err(err.into()), false, true);
        assert!(broken.repair_suggested && !broken.recommended && broken.note.contains("Error: 2"));
        assert_eq!(
            classify_winsxs(Err(err.into()), false, false).status_text,
            "分析失败"
        );
        assert_eq!(
            classify_winsxs(Ok(("".into(), true)), false, false).status_text,
            "待重启"
        );
        assert_eq!(
            classify_winsxs(Ok(("".into(), false)), false, false).status_text,
            "分析不完整"
        );
        let no = "Backups and Disabled Features : 9.5 GB\nComponent Store Cleanup Recommended : No";
        let result = classify_winsxs(Ok((no.into(), false)), false, false);
        assert_eq!(result.status_text, "无需清理");
        assert_eq!(result.reclaimable_bytes, 0);
        assert!(!result.recommended);
        let yes = "Number of Reclaimable Packages : 2\nComponent Store Cleanup Recommended : Yes";
        assert!(classify_winsxs(Ok((yes.into(), false)), false, false).recommended);
        assert!(!classify_winsxs(Ok((yes.into(), false)), true, false).recommended);
    }

    #[test]
    fn never_mix_recycling_with_emptying_or_fall_back_to_a_drive_root() {
        let target = |strategy| {
            Arc::new(ScannedRuleTargets {
                id: "demo".into(),
                title: "demo".into(),
                requires_admin: false,
                files: vec![],
                strategy,
            })
        };
        let empty = target(CleanStrategy::EmptyRecycleBin {
            preview: RecycleBinReport::default(),
        });
        let regular = target(CleanStrategy::RecyclePaths {
            recreate_dirs: vec![],
        });
        assert!(validate_selection(&[empty.clone(), regular.clone()], true).is_err());
        assert!(validate_selection(&[regular, empty], true).is_err());
        assert!(validate_selection(&[], true).is_err());
        for root in [
            r"C:\",
            r"\\server\share\cache",
            r"..\temp",
            r"D:\Cache\..\Users",
        ] {
            assert!(!is_local_subpath(Path::new(root)));
        }
        assert!(is_recent_file(None, SystemTime::now(), MIN_AGE_SECS));
        assert!(protected_root(Path::new(r"D:\Users\me\Documents")));
        assert!(is_excluded_path(Path::new(
            r"C:\Users\me\.gemini\tmp\project\chats\session.json"
        )));
    }

    #[test]
    #[ignore = "Read-only inventory of current machine; no cleaning, DISM or repair"]
    fn preview_all_cleanup_rules_on_current_machine() {
        let catalog = preset_catalog_skeleton();
        let report = scan_disk_cleanup(false);
        assert_eq!(catalog.items.len(), report.items.len());
        let mut ids = HashSet::new();
        let mut regular = (0u64, 0u64, 0u64);
        for item in &report.items {
            let spec = catalog.items.iter().find(|s| s.id == item.id).unwrap();
            assert_eq!(item.category, spec.category, "{}", item.id);
            assert!(ids.insert(&item.id));
            if let Some(target) = &item.target {
                if matches!(target.strategy, CleanStrategy::RecyclePaths { .. }) {
                    assert_eq!(item.file_count, target.files.len() as u64);
                    assert_eq!(
                        item.reclaimable_bytes,
                        target.files.iter().map(|f| f.stamp.size).sum::<u64>()
                    );
                    if item.actionable(false) {
                        regular.0 += 1;
                        regular.1 += item.file_count;
                        regular.2 += item.reclaimable_bytes;
                        println!(
                            "{} {} files {} bytes",
                            item.id, item.file_count, item.reclaimable_bytes
                        );
                    }
                }
            }
        }
        println!(
            "{} rules in {} ms | regular user file groups {} files {} bytes {}",
            ids.len(),
            report.scan_ms,
            regular.0,
            regular.1,
            regular.2
        );
    }

    #[test]
    #[ignore = "Read-only inventory of the current user's extra cache directories"]
    fn preview_extra_cache_rules_on_current_machine() {
        let ids: Vec<_> = EXTRA_CACHE_SPECS.iter().map(|s| s.0.to_owned()).collect();
        let report = scan_selected_disk_cleanup_with_progress(false, &ids, |_, _| {}, |_| {});
        assert_eq!(report.items.len(), ids.len());
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), ids.len());
        println!("{} rules in {} ms", ids.len(), report.scan_ms);
        for item in report.items {
            if item.file_count > 0 {
                println!(
                    "{} {} files {} bytes",
                    item.id, item.file_count, item.reclaimable_bytes
                );
            }
        }
    }

    #[test]
    fn protects_critical_blacklisted_paths_and_databases() {
        assert!(is_excluded_path(Path::new(
            r"C:\ProgramData\Package Cache\foo.msi"
        )));
        assert!(is_excluded_path(Path::new(
            r"C:\ProgramData\NVIDIA\NGX\models"
        )));
        assert!(is_excluded_path(Path::new(
            r"C:\Users\me\AppData\Local\Google\Chrome\User Data\Default\Cookies"
        )));
        assert!(is_excluded_path(Path::new(
            r"C:\Users\me\AppData\Local\Microsoft\Edge\User Data\Default\Login Data"
        )));
        assert!(is_excluded_path(Path::new(
            r"C:\Users\me\Documents\WeChat Files\wxid_1\Msg"
        )));
        assert!(is_excluded_path(Path::new(
            r"D:\SteamLibrary\steamapps\common\Game"
        )));
        assert!(is_excluded_path(Path::new(
            r"C:\Windows\SoftwareDistribution\DataStore\DataStore.edb"
        )));
        assert!(is_excluded_path(Path::new(
            r"C:\Windows\System32\kernel32.dll"
        )));
        assert!(!is_excluded_path(Path::new(
            r"C:\Windows\System32\DriverStore\Temp\stale.tmp"
        )));
        assert!(!is_excluded_path(Path::new(
            r"C:\Users\me\AppData\Local\Temp\old.tmp"
        )));
    }

    #[test]
    fn recent_write_guard_protects_last_10_minutes() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10_000);
        let fresh = Some(now - std::time::Duration::from_secs(120));
        let stale = Some(now - std::time::Duration::from_secs(601));
        assert!(is_recent_file(fresh, now, MIN_AGE_SECS));
        assert!(!is_recent_file(stale, now, MIN_AGE_SECS));
    }

    #[test]
    fn semver_and_wps_dedup_keep_strictly_newest_version() {
        let files = vec![
            (
                PathBuf::from("codex-command-runner-0.8.0-alpha.exe"),
                "codex-command-runner-0.8.0-alpha.exe".into(),
                50,
            ),
            (
                PathBuf::from("codex-command-runner-0.8.0.exe"),
                "codex-command-runner-0.8.0.exe".into(),
                40,
            ),
            (
                PathBuf::from("codex-command-runner-0.7.9.exe"),
                "codex-command-runner-0.7.9.exe".into(),
                30,
            ),
        ];
        let stale = dedup_semver_files(&files);
        assert!(!stale.contains(&PathBuf::from("codex-command-runner-0.8.0.exe")));
        assert_eq!(stale.len(), 2);

        let wps = vec![
            (PathBuf::from("addon_1.0.9"), "addon_1.0.9".into()),
            (PathBuf::from("addon_1.0.12"), "addon_1.0.12".into()),
        ];
        assert_eq!(
            dedup_wps_addon_dirs(&wps),
            vec![PathBuf::from("addon_1.0.9")]
        );
    }

    #[test]
    fn dism_parser_handles_sizes_and_localized_output() {
        let sample = "\
            Backups and Disabled Features : 420.5 MB\r\n\
            Cache and Temporary Data : 10.0 MB\r\n\
            Number of Reclaimable Packages : 3\r\n\
            Component Store Cleanup Recommended : Yes\r\n";
        let info = parse_dism_analyze_report(sample);
        assert!(info.recommended);
        assert_eq!(info.reclaimable_packages, 3);
        assert!(info.reclaimable_bytes > 430 * 1024 * 1024);

        assert!(parse_dism_recommend_cleanup("组件存储清理推荐 : 是\r\n"));
        assert!(!parse_dism_recommend_cleanup(
            "Component Store Cleanup Recommended : No\r\n"
        ));
        assert!(is_guid_temp_dirname(
            ".01234567-89ab-cdef-0123-456789abcdef"
        ));
        assert!(!is_guid_temp_dirname("ms-vscode.cpptools-1.2.3"));
    }

    #[test]
    fn pnputil_stale_selector_keeps_newest_date_and_bound_drivers() {
        let entries = vec![
            OemDriverEntry {
                oem_inf: "oem6.inf".into(),
                original_name: "voice.inf".into(),
                date_ymd: (2026, 10, 16),
                version: vec![1, 0, 4, 55794],
                version_raw: "10/16/2026 1.0.4.55794".into(),
            },
            OemDriverEntry {
                oem_inf: "oem111.inf".into(),
                original_name: "voice.inf".into(),
                date_ymd: (2026, 6, 16),
                version: vec![1, 0, 4, 7057],
                version_raw: "06/16/2026 1.0.4.7057".into(),
            },
            OemDriverEntry {
                oem_inf: "oem20.inf".into(),
                original_name: "bound.inf".into(),
                date_ymd: (2025, 1, 1),
                version: vec![1, 0],
                version_raw: "01/01/2025 1.0".into(),
            },
            OemDriverEntry {
                oem_inf: "oem21.inf".into(),
                original_name: "bound.inf".into(),
                date_ymd: (2026, 1, 1),
                version: vec![2, 0],
                version_raw: "01/01/2026 2.0".into(),
            },
        ];
        let mut bound = HashSet::new();
        bound.insert("oem20.inf".into());
        let stale = select_stale_oem_infs(&entries, &bound);
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].oem_inf, "oem111.inf");
    }

    #[test]
    fn numeric_plugin_dedup_and_selective_scan_work() {
        let tmp = std::env::temp_dir().join(format!(
            "md_cleaner_test_{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(1)
        ));
        let v1 = tmp.join("7734");
        let v2 = tmp.join("8043");
        let v3_empty = tmp.join("9000");
        let _ = fs::create_dir_all(&v1);
        let _ = fs::create_dir_all(&v2);
        let _ = fs::create_dir_all(&v3_empty);
        let _ = fs::write(v1.join("a.dll"), b"old");
        let _ = fs::write(v2.join("a.dll"), b"new");
        let dirs = vec![
            (v1.clone(), "7734".into()),
            (v2.clone(), "8043".into()),
            (v3_empty.clone(), "9000".into()),
        ];
        let stale = dedup_numeric_plugin_dirs(&dirs);
        assert_eq!(stale, vec![v1.clone()]);
        let _ = fs::remove_dir_all(&tmp);

        let selected = vec!["win_uwp_temp".to_string()];
        let mut streamed = Vec::new();
        let report = scan_selected_disk_cleanup_with_progress(
            false,
            &selected,
            |_, _| {},
            |item| streamed.push(item.id.clone()),
        );
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].id, "win_uwp_temp");
        assert_eq!(streamed, vec!["win_uwp_temp".to_string()]);
    }
}
