use super::*;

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
    on_progress: impl FnMut(u8, &str),
) -> DiskSpaceAnalysisReport {
    clear_cancel();
    analyze_space_prepared(target_root, on_progress)
}

pub(crate) fn analyze_space_prepared(
    target_root: &Path,
    mut on_progress: impl FnMut(u8, &str),
) -> DiskSpaceAnalysisReport {
    if is_cancel_requested() {
        return DiskSpaceAnalysisReport { target_root:target_root.to_string_lossy().to_string(), ..Default::default() };
    }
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

pub(super) fn resolve_safe_scan_root_allow_drive(path: &Path) -> Option<(PathBuf, bool)> {
    if !path.exists() {
        return None;
    }
    let was_j = is_reparse_point(path);
    if !was_j {
        return path.is_dir().then(|| (path.to_path_buf(), false));
    }
    resolve_safe_scan_root(path)
}

pub(super) fn push_top_file(heap: &mut BinaryHeap<Reverse<(u64, String)>>, sz: u64, path: &str, max_len: usize) {
    if heap.len() < max_len {
        heap.push(Reverse((sz, path.to_string())));
    } else if let Some(mut min_top) = heap.peek_mut() {
        if sz > min_top.0 .0 {
            *min_top = Reverse((sz, path.to_string()));
        }
    }
}

pub(super) fn scan_subtree_fast(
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

pub(super) fn protected_space_path(p: &Path) -> bool {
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

