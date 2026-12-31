use super::*;
use crate::features::cleaner::catalog::{
    extra_cache_files, format_scan_size, push_dism_rule, scan_recycle_bin, EXTRA_CACHE_SPECS,
};

pub fn scan_selected_disk_cleanup_with_progress(
    is_elevated: bool,
    selected_ids: &[String],
    on_progress: impl FnMut(u8, &str),
    on_rule_done: impl FnMut(&CleanItemReport),
) -> DiskCleanScanReport {
    clear_cancel();
    scan_selected_prepared(is_elevated, selected_ids, on_progress, on_rule_done)
}

/// Single-flight caller clears cancellation before returning its worker permit.
/// Do not reset it here: a cancellation between dispatch and startup is real.
pub(crate) fn scan_selected_prepared(
    is_elevated: bool,
    selected_ids: &[String],
    mut on_progress: impl FnMut(u8, &str),
    mut on_rule_done: impl FnMut(&CleanItemReport),
) -> DiskCleanScanReport {
    let selected_set: HashSet<&str> = selected_ids.iter().map(String::as_str).collect();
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

    // 3.3 浏览器与 WebView2 缓存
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

pub(super) fn collect_stale_old_updater_binaries(local_app_data: &Path) -> Vec<PathBuf> {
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

