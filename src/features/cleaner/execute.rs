use super::*;

pub(super) fn validate_selection(selected: &[Arc<ScannedRuleTargets>], elevated: bool) -> Result<(), String> {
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
    on_progress: impl FnMut(u8, &str),
) -> Result<DiskCleanExecuteResult, String> {
    clear_cancel();
    execute_prepared(cmd, is_elevated, on_progress)
}

/// Caller owns a single-flight permit and initialized cancellation before dispatch.
pub(crate) fn execute_prepared(
    cmd: &DiskCleanExecuteCmd,
    is_elevated: bool,
    mut on_progress: impl FnMut(u8, &str),
) -> Result<DiskCleanExecuteResult, String> {
    if is_cancel_requested() { return Err("Cleanup cancelled before start".into()); }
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

