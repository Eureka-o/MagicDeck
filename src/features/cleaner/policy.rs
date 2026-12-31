use super::*;

pub fn is_excluded_path(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    let has_parent_dir = lower.contains("..\\")
        || lower.contains("../")
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
    let exempt_driverstore_temp = !has_parent_dir
        && (lower.contains("\\system32\\driverstore\\temp\\")
            || lower.ends_with("\\system32\\driverstore\\temp"))
        && !matches!(
            path.extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str(),
            "sys" | "dll" | "exe" | "inf" | "cat"
        );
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
    if PROTECTED_FRAGMENTS
        .iter()
        .any(|f| !(exempt_driverstore_temp && *f == "\\system32\\") && lower.contains(f))
    {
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

pub(super) fn decode_windows_bytes(bytes: &[u8]) -> String {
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

pub(super) fn strip_verbatim_prefix(p: PathBuf) -> PathBuf {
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
pub(super) fn resolve_safe_scan_root(path: &Path) -> Option<(PathBuf, bool)> {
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

pub(super) fn protected_root(path: &Path) -> bool {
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

pub(super) fn is_local_subpath(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    path.is_absolute()
        && path.parent().is_some()
        && matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        && !path.components().any(|c| c == Component::ParentDir)
}

pub(super) fn is_guid_temp_dirname(name: &str) -> bool {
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

pub(super) fn is_reparse_point(path: &Path) -> bool {
    fs_safe::is_reparse_path(path)
}

use fs_safe::FileStamp;

#[derive(Debug, Clone)]
pub(super) struct ScannedFile {
    pub(super) path: PathBuf,
    pub(super) stamp: FileStamp,
}

pub(super) fn file_stamp(path: &Path) -> Option<(FileStamp, u32)> {
    let (_, stamp, links) = open_scanned_file(path, false)?;
    Some((stamp, links))
}

pub(super) fn open_scanned_file(path: &Path, deleting: bool) -> Option<(Handle, FileStamp, u32)> {
    if !is_local_subpath(path) || is_excluded_path(path) {
        return None;
    }
    fs_safe::open_regular_file(path, deleting)
}

impl ScannedFile {
    pub(super) fn unchanged(&self) -> bool {
        file_stamp(&self.path) == Some((self.stamp, 1))
    }

    pub(super) fn delete_if_unchanged(&self) -> bool {
        if !is_local_subpath(&self.path) || is_excluded_path(&self.path) {
            return false;
        }
        fs_safe::delete_file_verified(&self.path, Some(self.stamp))
    }
}

#[derive(Default)]
pub(super) struct WalkStats {
    pub(super) reclaimable_bytes: u64,
    pub(super) hardlink_skipped_bytes: u64,
    pub(super) file_count: u64,
    pub(super) sample_paths: Vec<String>,
    pub(super) top_samples: BinaryHeap<Reverse<(u64, String)>>,
}

impl WalkStats {
    pub(super) fn record_sample(&mut self, size: u64, path: &Path) {
        let entry = (size, path.to_string_lossy().to_string());
        if self.top_samples.len() < 8 {
            self.top_samples.push(Reverse(entry));
        } else if let Some(mut min_entry) = self.top_samples.peek_mut() {
            if size > min_entry.0 .0 {
                *min_entry = Reverse(entry);
            }
        }
    }

    pub(super) fn merge(&mut self, other: WalkStats) {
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

    pub(super) fn finalize_samples(&mut self) {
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

pub(super) fn collect_tree_stats(
    root: &Path,
    min_age_secs: u64,
    ext_filter: Option<&[&str]>,
    depth_limit: usize,
    out_paths: &mut Vec<PathBuf>,
) -> WalkStats {
    collect_tree_stats_impl(root, min_age_secs, ext_filter, depth_limit, false, out_paths)
}

pub(super) fn collect_tree_stats_follow_root(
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

pub(super) fn collect_tree_stats_impl(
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

pub(super) fn collect_direct_children_stats(
    root: &Path,
    min_age_secs: u64,
    ext_filter: Option<&[&str]>,
) -> (WalkStats, Vec<PathBuf>) {
    let mut out_paths = Vec::new();
    let stats = collect_tree_stats(root, min_age_secs, ext_filter, 0, &mut out_paths);
    (stats, out_paths)
}

pub(super) fn fixed_drive_roots() -> Vec<PathBuf> {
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

#[derive(Clone, Debug, Default)]
pub struct DriveSpaceInfo {
    pub letter: String,
    pub is_system: bool,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

pub fn query_drive_spaces() -> Vec<DriveSpaceInfo> {
    let sys_drive = std::env::var("SystemDrive")
        .unwrap_or_else(|_| "C:".to_string())
        .trim_end_matches('\\')
        .to_ascii_uppercase();
    let mut out = Vec::new();
    for root in fixed_drive_roots() {
        let mut avail = 0u64;
        let mut total = 0u64;
        let mut free = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide(&root.to_string_lossy()).as_ptr(),
                &raw mut avail,
                &raw mut total,
                &raw mut free,
            ) != 0
        };
        if !ok || total == 0 {
            continue;
        }
        let letter = root
            .to_string_lossy()
            .trim_end_matches('\\')
            .to_ascii_uppercase();
        out.push(DriveSpaceInfo {
            is_system: letter == sys_drive,
            letter,
            total_bytes: total,
            free_bytes: avail,
        });
    }
    out.sort_by_key(|d| (!d.is_system, d.letter.clone()));
    out
}

pub(super) fn drive_free_bytes(root: &Path) -> u64 {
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

pub(super) fn running_process_names() -> HashSet<String> {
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

pub(super) fn find_running_blocker(running: &HashSet<String>, watch_procs: &[&str]) -> Option<String> {
    for p in watch_procs {
        if running.contains(&p.to_ascii_lowercase()) {
            return Some((*p).to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driverstore_temp_exemption_keeps_traversal_and_filename_guards() {
        assert!(!is_excluded_path(Path::new(r"C:\Windows\System32\DriverStore\Temp\foo.tmp")));
        assert!(is_excluded_path(Path::new(r"C:\Windows\System32\DriverStore\Temp\bar.sys")));
        assert!(is_excluded_path(Path::new(r"C:\Windows\System32\DriverStore\Temp\foo.lock")));
        assert!(is_excluded_path(Path::new(r"C:\Windows\System32\DriverStore\Temp\..\..\config\SAM")));
    }
}
