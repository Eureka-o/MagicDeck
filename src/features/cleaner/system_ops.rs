use super::*;

// Shell recycling is deliberately separate from permanent deletion. No direct-delete fallback.
pub(super) fn recycle_files_batch(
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

pub(super) fn delete_files_direct_batch(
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

pub(super) fn empty_recycle_bin_win32(drive_root: Option<&str>) -> Result<(), String> {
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

#[derive(Clone, Debug)]
pub(super) struct OemDriverEntry {
    pub(super) oem_inf: String,
    pub(super) original_name: String,
    pub(super) date_ymd: (u32, u32, u32),
    pub(super) version: Vec<u64>,
    pub(super) version_raw: String,
}

#[derive(Default)]
pub(super) struct OemDriverScanResult {
    pub(super) oem_infs: Vec<String>,
    pub(super) total_bytes: u64,
    pub(super) samples: Vec<String>,
}

pub(super) fn parse_pnputil_date_version(raw: &str) -> ((u32, u32, u32), Vec<u64>) {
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

pub(super) fn select_stale_oem_infs(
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

pub(super) fn scan_stale_oem_drivers(sys_root: &Path) -> OemDriverScanResult {
    let Ok(drv_out) = Command::new(crate::native::win32::system32_exe("pnputil.exe"))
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
    if let Ok(dev_out) = Command::new(crate::native::win32::system32_exe("pnputil.exe"))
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

pub(super) fn dir_bytes_quick(dir: &Path, max_depth: usize) -> u64 {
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
pub(super) struct SqliteScanResult {
    pub(super) paths: Vec<PathBuf>,
    pub(super) estimated_bytes: u64,
    pub(super) samples: Vec<String>,
}

pub(super) fn estimate_sqlite_waste_bytes(db_path: &Path) -> Option<u64> {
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

pub(super) fn scan_sqlite_bloat(app_data: &Path, local_app_data: &Path) -> SqliteScanResult {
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

pub(super) fn run_sqlite_vacuum_batch(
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

pub(super) fn delete_pnp_drivers_batch(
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
        let out = Command::new(crate::native::win32::system32_exe("pnputil.exe"))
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
