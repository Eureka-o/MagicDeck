use std::collections::HashSet;
use std::path::PathBuf;

use windows_reactor::*;

use super::main_window::{MainMsg, MainWindow, UiColors};
use crate::features::cleaner::{
    self, CleanItemReport, DiskCleanExecuteCmd, DiskCleanExecuteResult, DiskCleanScanReport,
    DiskSpaceAnalysisReport, SpaceHogEntry,
};
use crate::native::{registry, win32};
use serde::{Deserialize, Serialize};

const PREFERENCES_KEY: &str = "Cleaner.Options";
const BIN: &str = "win_recycle_bin";

#[derive(Serialize, Deserialize)]
struct CleanerPreferences {
    checked: Vec<String>,
    use_recycle_bin: bool,
}

impl CleanerPreferences {
    fn load(items: &[CleanItemReport], value: Option<&str>) -> (HashSet<String>, bool) {
        let Some(saved) = value.and_then(|s| serde_json::from_str::<Self>(s).ok()) else {
            return (recommended(items), true);
        };
        let mut checked: HashSet<_> = saved
            .checked
            .into_iter()
            .filter(|id| items.iter().any(|item| item.id == *id))
            .collect();
        if checked.len() > 1 {
            checked.remove(BIN);
        }
        (checked, saved.use_recycle_bin)
    }
}

fn actionable_found(items: &[CleanItemReport], elevated: bool) -> HashSet<String> {
    items
        .iter()
        .filter(|i| i.scanned && !manual_only(&i.id) && i.actionable(elevated))
        .map(|i| i.id.clone())
        .collect()
}

fn extract_sample_path(entry: &str) -> Option<&str> {
    let trimmed = entry.trim();
    let raw = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split_once("] ").map(|(_, p)| p.trim())?
    } else {
        trimmed
    };
    let bytes = raw.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(raw)
    } else {
        None
    }
}

fn recommended(items: &[CleanItemReport]) -> HashSet<String> {
    items
        .iter()
        .filter(|i| i.checked_by_default && !manual_only(&i.id))
        .map(|i| i.id.clone())
        .collect()
}

fn manual_only(id: &str) -> bool {
    id.starts_with("dev_")
        || matches!(
            id,
            BIN | "win_windows_old"
                | "win_old_pnp_drivers"
                | "win_winsxs"
                | "app_sqlite_vacuum"
                | "win_update_dl"
                | "unreal_ddc"
                | "adobe_media"
                | "gpu_shaders"
                | "nvidia_compute"
                | "win_dumps"
                | "browser_crash"
                | "desktop_crash"
        )
}

fn set_choice(checked: &mut HashSet<String>, id: &str, on: bool) {
    if on {
        if id == BIN {
            checked.clear();
        } else {
            checked.remove(BIN);
        }
        checked.insert(id.into());
    } else {
        checked.remove(id);
    }
}

const CATEGORY_ORDER: &[&str] = &[
    "临时文件",
    "系统维护",
    "浏览器与应用",
    "桌面软件",
    "缓存文件",
    "开发工具",
    "游戏与创作",
    "系统相关",
    "过期文件",
    "深度优化与驱动",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum CleanerTab {
    Clean,
    Space,
}

#[derive(Clone)]
enum ConfirmAction {
    CleanSelected,
    RestoreWinsxsHealth,
    RecycleSpaceFile {
        path: String,
        name: String,
        bytes: u64,
    },
}

#[derive(Clone)]
pub enum CleanerMsg {
    SwitchTab(u8),   // 0 = Clean, 1 = Space
    StartScan(bool), // true scans the whole catalog without changing checked items
    ScanProgress {
        pct: u8,
        stage: String,
    },
    ScanRuleUpdate(CleanItemReport),
    ScanDone(DiskCleanScanReport),
    CleanProgress { pct: u8, stage: String },
    SetItemChecked { id: String, checked: bool },
    SelectItem(String),
    ToggleCollapse(String),
    ToggleResults,
    SetCategoryChecked {
        category: String,
        checked: bool,
    },
    ToggleRecycleBin(bool),
    SelectPreset(&'static str), // "default" | "all" | "none" | "reset"
    RequestClean,
    RequestRestoreHealth,
    ConfirmDialogClosed(ContentDialogResult),
    OpDone(Result<DiskCleanExecuteResult, String>),
    SpaceFileDone {
        path: String,
        result: Result<u64, String>,
    },
    CancelCurrent,
    SelectSpaceTarget(String),
    StartSpaceAnalysis,
    SpaceProgress { pct: u8, stage: String },
    SpaceDone(DiskSpaceAnalysisReport),
    RevealSpacePath(String),
    RequestRecycleSpaceFile { path: String, name: String, bytes: u64 },
}

pub struct CleanerState {
    tab: CleanerTab,
    report: DiskCleanScanReport,
    checked_ids: HashSet<String>,
    last_scanned_batch: Vec<String>,
    last_scan_incremental: bool,
    collapsed_cats: HashSet<String>,
    results_only: bool,
    selected_id: Option<String>,
    use_recycle_bin: bool,
    scanning: bool,
    busy: bool,
    confirm_action: Option<ConfirmAction>,
    progress_pct: u8,
    status_text: String,
    space_targets: Vec<(String, String)>,
    space_target_root: String,
    space_scanning: bool,
    space_progress_pct: u8,
    space_status_text: String,
    space_report: Option<DiskSpaceAnalysisReport>,
}

impl Default for CleanerState {
    fn default() -> Self {
        let skeleton = cleaner::preset_catalog_skeleton();
        let value = registry::get_hkcu_string(PREFERENCES_KEY);
        let (checked_ids, use_recycle_bin) =
            CleanerPreferences::load(&skeleton.items, value.as_deref());
        let selected_id = Some("win_user_temp".to_owned());
        let space_targets = cleaner::space_analysis_targets();
        let space_target_root = space_targets
            .first()
            .map(|(p, _)| p.clone())
            .unwrap_or_else(|| r"C:\".to_string());
        Self {
            tab: CleanerTab::Clean,
            report: skeleton,
            checked_ids,
            last_scanned_batch: Vec::new(),
            last_scan_incremental: false,
            results_only: false,
            collapsed_cats: CATEGORY_ORDER
                .iter()
                .skip(2)
                .map(|s| s.to_string())
                .collect(),
            selected_id,
            use_recycle_bin,
            scanning: false,
            busy: false,
            confirm_action: None,
            progress_pct: 0,
            status_text: "勾选项目后扫描（新增项自动补扫，保留已有结果）；选项与删除方式自动保存。".into(),
            space_targets,
            space_target_root,
            space_scanning: false,
            space_progress_pct: 0,
            space_status_text: "选择目标盘或用户目录后，点击“开始分析空间”".into(),
            space_report: None,
        }
    }
}

impl CleanerState {
    fn save_choices(&self) -> (Option<String>, Option<String>) {
        let prefs = CleanerPreferences {
            checked: self
                .report
                .items
                .iter()
                .filter(|i| self.checked_ids.contains(&i.id))
                .map(|i| i.id.clone())
                .collect(),
            use_recycle_bin: self.use_recycle_bin,
        };
        let result = serde_json::to_string(&prefs)
            .map_err(|e| e.to_string())
            .and_then(|json| {
                registry::write_hkcu_string(registry::H_SUPER_KEY, PREFERENCES_KEY, Some(&json))
            });
        (result.err().map(|e| format!("保存清理选项失败：{e}")), None)
    }

    fn ready_items(&self) -> Vec<&CleanItemReport> {
        let elevated = win32::is_elevated();
        self.report
            .items
            .iter()
            .filter(|i| self.checked_ids.contains(&i.id) && i.actionable(elevated))
            .collect()
    }

    fn unscanned_count(&self) -> usize {
        self.report
            .items
            .iter()
            .filter(|i| self.checked_ids.contains(&i.id) && !i.scanned)
            .count()
    }

    fn scan_batch(&self, all: bool) -> (Vec<String>, bool) {
        if all {
            return (
                self.report.items.iter().map(|i| i.id.clone()).collect(),
                false,
            );
        }
        let checked_items: Vec<&CleanItemReport> = self
            .report
            .items
            .iter()
            .filter(|i| self.checked_ids.contains(&i.id))
            .collect();
        let unscanned: Vec<String> = checked_items
            .iter()
            .filter(|i| !i.scanned)
            .map(|i| i.id.clone())
            .collect();
        if !unscanned.is_empty() && unscanned.len() < checked_items.len() {
            (unscanned, true)
        } else {
            (checked_items.iter().map(|i| i.id.clone()).collect(), false)
        }
    }

    fn start_scan(&mut self, ctx: &ComponentContext<MainWindow>, all: bool) -> Option<String> {
        if self.scanning || self.busy {
            return None;
        }
        if !all && self.checked_ids.is_empty() {
            return Some("请先勾选至少一个需要扫描的清理项".into());
        }
        let (selected, incremental) = self.scan_batch(all);
        let selected_set: HashSet<&str> = selected.iter().map(String::as_str).collect();
        self.results_only = false;
        self.last_scanned_batch = selected.clone();
        self.last_scan_incremental = incremental;
        for item in &mut self.report.items {
            if selected_set.contains(item.id.as_str()) {
                item.invalidate("扫描中…");
            } else if !incremental && !all && !item.scanned {
                item.invalidate("未扫描");
            }
        }
        self.scanning = true;
        self.progress_pct = 2;
        self.status_text = if incremental {
            format!("正在补扫新增 {} 项，保留已有扫描结果…", selected.len())
        } else {
            format!("正在扫描 {} 项，勾选范围保持不变…", selected.len())
        };
        let sender = ctx.completion();
        let elev = win32::is_elevated();
        std::thread::spawn(move || {
            let report = cleaner::scan_selected_disk_cleanup_with_progress(
                elev,
                &selected,
                |pct, stage| {
                    let _ = sender.clone().complete(MainMsg::Cleaner(
                        CleanerMsg::ScanProgress {
                            pct,
                            stage: stage.to_string(),
                        },
                    ));
                },
                |item| {
                    let _ = sender.clone().complete(MainMsg::Cleaner(
                        CleanerMsg::ScanRuleUpdate(item.clone()),
                    ));
                },
            );
            let _ = sender.complete(MainMsg::Cleaner(CleanerMsg::ScanDone(report)));
        });
        None
    }

    fn start_space_analysis(&mut self, ctx: &ComponentContext<MainWindow>) {
        if self.space_scanning {
            return;
        }
        self.space_scanning = true;
        self.space_progress_pct = 3;
        self.space_status_text = format!("正在分析 {} 的大目录与大文件…", self.space_target_root);
        let root = PathBuf::from(&self.space_target_root);
        let sender = ctx.completion();
        std::thread::spawn(move || {
            let report = cleaner::analyze_disk_space_with_progress(&root, |pct, stage| {
                let _ = sender.clone().complete(MainMsg::Cleaner(
                    CleanerMsg::SpaceProgress {
                        pct,
                        stage: stage.to_string(),
                    },
                ));
            });
            let _ = sender.complete(MainMsg::Cleaner(CleanerMsg::SpaceDone(report)));
        });
    }

    pub fn update(
        &mut self,
        msg: CleanerMsg,
        ctx: &ComponentContext<MainWindow>,
    ) -> (Option<String>, Option<String>) {
        if (self.busy || self.scanning || self.space_scanning || self.confirm_action.is_some())
            && matches!(
                &msg,
                CleanerMsg::StartScan(_)
                    | CleanerMsg::SetItemChecked { .. }
                    | CleanerMsg::SetCategoryChecked { .. }
                    | CleanerMsg::ToggleRecycleBin(_)
                    | CleanerMsg::SelectPreset(_)
                    | CleanerMsg::RequestClean
                    | CleanerMsg::RequestRestoreHealth
                    | CleanerMsg::StartSpaceAnalysis
                    | CleanerMsg::SelectSpaceTarget(_)
                    | CleanerMsg::RequestRecycleSpaceFile { .. }
            )
        {
            return (None, None);
        }
        match msg {
            CleanerMsg::SwitchTab(idx) => {
                self.tab = if idx == 1 {
                    CleanerTab::Space
                } else {
                    CleanerTab::Clean
                };
                (None, None)
            }
            CleanerMsg::StartScan(all) => (self.start_scan(ctx, all), None),
            CleanerMsg::CancelCurrent => {
                if self.scanning || self.busy || self.space_scanning {
                    cleaner::request_cancel();
                    if self.scanning {
                        self.status_text = "正在取消扫描…".into();
                    } else if self.busy {
                        self.status_text = "正在取消后续清理（等待当前文件/数据库收尾）…".into();
                    } else if self.space_scanning {
                        self.space_status_text = "正在取消空间分析…".into();
                    }
                }
                (None, None)
            }
            CleanerMsg::ScanProgress { pct, stage } => {
                if self.scanning {
                    self.progress_pct = pct.min(100);
                    self.status_text = format!("[{}%] {}", self.progress_pct, stage);
                }
                (None, None)
            }
            CleanerMsg::ScanRuleUpdate(updated) => {
                if let Some(slot) = self.report.items.iter_mut().find(|i| i.id == updated.id) {
                    *slot = updated;
                }
                (None, None)
            }
            CleanerMsg::CleanProgress { pct, stage } => {
                if self.busy {
                    self.progress_pct = pct.min(100);
                    self.status_text = format!("[{}%] {}", self.progress_pct, stage);
                }
                (None, None)
            }
            CleanerMsg::ToggleRecycleBin(checked) => {
                self.use_recycle_bin = checked;
                self.save_choices()
            }
            CleanerMsg::ScanDone(report) => {
                self.scanning = false;
                self.progress_pct = 100;
                for item in report.items {
                    if let Some(slot) = self.report.items.iter_mut().find(|i| i.id == item.id) {
                        *slot = item;
                    }
                }
                self.report.recycle_bin = report.recycle_bin;
                self.report.system_drive_free_bytes = report.system_drive_free_bytes;
                self.report.scan_ms = report.scan_ms;

                let ready = self.ready_items();
                let count = ready.len();
                let first = ready.first().map(|i| i.id.clone());
                let issue = self
                    .report
                    .items
                    .iter()
                    .find(|i| i.scanned && i.repair_suggested);
                self.selected_id = issue
                    .map(|i| i.id.clone())
                    .or(first)
                    .or_else(|| self.last_scanned_batch.first().cloned());
                self.collapsed_cats = CATEGORY_ORDER
                    .iter()
                    .filter(|&&cat| {
                        !self.report.items.iter().any(|i| {
                            i.category == cat
                                && i.scanned
                                && (i.reclaimable_bytes > 0
                                    || i.repair_suggested
                                    || i.id == "win_winsxs")
                        })
                    })
                    .map(|s| s.to_string())
                    .collect();
                let verb = if self.last_scan_incremental {
                    "已补扫"
                } else {
                    "已扫描"
                };
                self.status_text = format!(
                    "{verb} {} 项，用时 {:.1} 秒。{}",
                    self.last_scanned_batch.len(),
                    report.scan_ms as f64 / 1000.0,
                    if issue.is_some() {
                        "WinSxS 建议修复，可单独处理。"
                    } else if count == 0 {
                        "已选范围内无可执行项，可查看其他扫描结果。"
                    } else {
                        "可取消勾选不想处理的项目。"
                    }
                );
                (None, None)
            }
            CleanerMsg::SetItemChecked { id, checked } => {
                set_choice(&mut self.checked_ids, &id, checked);
                self.selected_id = Some(id);
                self.save_choices()
            }
            CleanerMsg::SelectItem(id) => {
                self.selected_id = Some(id);
                (None, None)
            }
            CleanerMsg::ToggleResults => {
                self.results_only = !self.results_only;
                if self.results_only {
                    self.collapsed_cats.clear();
                }
                (None, None)
            }
            CleanerMsg::ToggleCollapse(cat) => {
                if !self.collapsed_cats.remove(&cat) {
                    self.collapsed_cats.insert(cat);
                }
                (None, None)
            }
            CleanerMsg::SetCategoryChecked { category, checked } => {
                let elevated = win32::is_elevated();
                for item in self.report.items.iter().filter(|i| {
                    i.category == category
                        && !manual_only(&i.id)
                        && (!self.results_only || i.actionable(elevated))
                }) {
                    set_choice(&mut self.checked_ids, &item.id, checked);
                }
                self.save_choices()
            }
            CleanerMsg::SelectPreset(preset) => {
                if preset != "collapse" {
                    self.results_only = false;
                }
                match preset {
                    "collapse" => {
                        if self.collapsed_cats.is_empty() {
                            self.collapsed_cats =
                                CATEGORY_ORDER.iter().map(|s| s.to_string()).collect();
                        } else {
                            self.collapsed_cats.clear();
                        }
                        return (None, None);
                    }
                    "default" => self.checked_ids = recommended(&self.report.items),
                    "found" => {
                        let elev = win32::is_elevated();
                        self.checked_ids = actionable_found(&self.report.items, elev);
                    }
                    "all" => {
                        self.checked_ids = self
                            .report
                            .items
                            .iter()
                            .filter(|i| !manual_only(&i.id))
                            .map(|i| i.id.clone())
                            .collect()
                    }
                    "reset" => {
                        self.report = cleaner::preset_catalog_skeleton();
                        self.results_only = false;
                        self.last_scanned_batch.clear();
                        self.progress_pct = 0;
                        self.status_text = "已清空扫描结果，保留当前勾选。".into();
                        return (None, None);
                    }
                    _ => self.checked_ids.clear(),
                }
                self.save_choices()
            }
            CleanerMsg::RequestClean => {
                if self.unscanned_count() > 0 {
                    return (Some("勾选范围已变化，请扫描后再清理。".into()), None);
                }
                if self.ready_items().is_empty() {
                    return (
                        Some("没有可执行的项目，请检查扫描结果或权限。".into()),
                        None,
                    );
                }
                self.confirm_action = Some(ConfirmAction::CleanSelected);
                (None, None)
            }
            CleanerMsg::RequestRestoreHealth => {
                if self.scanning || self.busy {
                    return (None, None);
                }
                self.confirm_action = Some(ConfirmAction::RestoreWinsxsHealth);
                (None, None)
            }
            CleanerMsg::ConfirmDialogClosed(res) => {
                let action = self.confirm_action.take();
                if res != ContentDialogResult::Primary {
                    return (None, None);
                }
                match action {
                    Some(ConfirmAction::CleanSelected) => {
                        if self.scanning || self.busy {
                            return (None, None);
                        }
                        let items = self.ready_items();
                        if items.is_empty() || self.unscanned_count() > 0 {
                            return (Some("清理范围已变化，请重新扫描。".into()), None);
                        }
                        let cmd = DiskCleanExecuteCmd::selected(&items, self.use_recycle_bin);
                        self.busy = true;
                        self.progress_pct = 2;
                        self.status_text = "[2%] 正在核对文件状态，请勿关闭窗口…".into();
                        let elev = win32::is_elevated();
                        let done = ctx.completion();
                        std::thread::spawn(move || {
                            let res = cleaner::execute_disk_cleanup_with_progress(
                                &cmd,
                                elev,
                                |pct, stage| {
                                    let _ = done.clone().complete(MainMsg::Cleaner(
                                        CleanerMsg::CleanProgress {
                                            pct,
                                            stage: stage.to_string(),
                                        },
                                    ));
                                },
                            );
                            let _ = done.complete(MainMsg::Cleaner(CleanerMsg::OpDone(res)));
                        });
                        (None, None)
                    }
                    Some(ConfirmAction::RestoreWinsxsHealth) => {
                        if self.scanning || self.busy {
                            return (None, None);
                        }
                        self.busy = true;
                        self.progress_pct = 4;
                        self.status_text = "[4%] 正在调用 DISM /RestoreHealth 修复组件存储…".into();
                        let cmd = DiskCleanExecuteCmd::restore_health();
                        let elev = win32::is_elevated();
                        let done = ctx.completion();
                        std::thread::spawn(move || {
                            let res = cleaner::execute_disk_cleanup_with_progress(
                                &cmd,
                                elev,
                                |pct, stage| {
                                    let _ = done.clone().complete(MainMsg::Cleaner(
                                        CleanerMsg::CleanProgress {
                                            pct,
                                            stage: stage.to_string(),
                                        },
                                    ));
                                },
                            );
                            let _ = done.complete(MainMsg::Cleaner(CleanerMsg::OpDone(res)));
                        });
                        (None, None)
                    }
                    Some(ConfirmAction::RecycleSpaceFile { path, bytes, .. }) => {
                        let entry = self
                            .space_report
                            .as_ref()
                            .and_then(|sr| {
                                sr.top_files
                                    .iter()
                                    .find(|f| f.path == path && f.bytes == bytes && f.can_recycle())
                            })
                            .cloned();
                        let Some(entry) = entry else {
                            return (
                                Some("文件受保护或扫描结果已失效，请重新分析。".into()),
                                None,
                            );
                        };
                        self.busy = true;
                        self.space_status_text = "正在移入回收站…".into();
                        let done = ctx.completion();
                        std::thread::spawn(move || {
                            let result = cleaner::recycle_analyzed_file(&entry);
                            let _ = done.complete(MainMsg::Cleaner(CleanerMsg::SpaceFileDone {
                                path,
                                result,
                            }));
                        });
                        (None, None)
                    }
                    None => (None, None),
                }
            }
            CleanerMsg::SpaceFileDone { path, result } => {
                self.busy = false;
                match result {
                    Ok(bytes) => {
                        if let Some(sr) = self.space_report.as_mut() {
                            sr.top_files.retain(|f| f.path != path);
                        }
                        if let Some(bin) = self.report.items.iter_mut().find(|i| i.id == BIN) {
                            bin.invalidate("需重扫");
                        }
                        self.space_status_text = format!(
                            "已移入回收站 {}。重新分析可更新磁盘统计。",
                            format_bytes(bytes)
                        );
                        (None, Some(self.space_status_text.clone()))
                    }
                    Err(e) => {
                        self.space_status_text = e.clone();
                        (Some(e), None)
                    }
                }
            }
            CleanerMsg::OpDone(res) => {
                self.busy = false;
                match res {
                    Ok(result) => {
                        self.results_only = false;
                        self.progress_pct = 100;
                        self.status_text = result.message.clone();
                        self.report.recycle_bin = result.recycle_bin;
                        self.report.system_drive_free_bytes = result.free_bytes_after;
                        if result.outcomes.is_empty() {
                            // The only non-selection action on this page is RestoreHealth.
                            if let Some(ws) =
                                self.report.items.iter_mut().find(|i| i.id == "win_winsxs")
                            {
                                ws.invalidate("修复后需重扫");
                            }
                        }
                        for (id, status) in result.outcomes {
                            if let Some(item) = self.report.items.iter_mut().find(|i| i.id == id) {
                                item.invalidate(&status);
                            }
                        }
                        self.space_report = None;
                        self.space_status_text = "磁盘内容已变化，请重新分析。".into();
                        (None, None)
                    }
                    Err(e) => {
                        self.status_text = e.clone();
                        (Some(e), None)
                    }
                }
            }
            CleanerMsg::SelectSpaceTarget(root) => {
                if !self.space_scanning {
                    if self.space_target_root != root {
                        self.space_report = None;
                        self.space_progress_pct = 0;
                        self.space_status_text = "点击“开始分析空间”查看当前目标。".into();
                        self.space_target_root = root;
                    }
                }
                (None, None)
            }
            CleanerMsg::StartSpaceAnalysis => {
                self.start_space_analysis(ctx);
                (None, None)
            }
            CleanerMsg::SpaceProgress { pct, stage } => {
                if self.space_scanning {
                    self.space_progress_pct = pct.min(100);
                    self.space_status_text = format!("[{}%] {}", self.space_progress_pct, stage);
                }
                (None, None)
            }
            CleanerMsg::SpaceDone(rep) => {
                self.space_scanning = false;
                self.space_progress_pct = 100;
                self.space_status_text = format!(
                    "分析完成（{} ms）：共统计 {} 个文件（约 {}）",
                    rep.scan_ms,
                    rep.scanned_files,
                    format_bytes(rep.scanned_bytes)
                );
                self.space_report = Some(rep);
                (None, None)
            }
            CleanerMsg::RevealSpacePath(path) => match cleaner::reveal_in_explorer(&path) {
                Ok(()) => (None, None),
                Err(e) => (Some(e), None),
            },
            CleanerMsg::RequestRecycleSpaceFile { path, name, bytes } => {
                self.confirm_action = Some(ConfirmAction::RecycleSpaceFile { path, name, bytes });
                (None, None)
            }
        }
    }

    pub fn confirm_dialog(&self, ctx: &mut ViewContext<MainWindow>) -> Option<ContentDialog> {
        let action = self.confirm_action.as_ref()?;
        match action {
            ConfirmAction::CleanSelected => {
                let scanned_checked = self.ready_items();
                let count = scanned_checked.len();
                let total = format_bytes(self.selected_reclaimable_bytes());
                if scanned_checked.iter().any(|i| i.id == BIN) {
                    let text = format!(
                        "将永久清空扫描中列出的本地磁盘回收站，扫描时共 {} 项（约 {total}）。此操作无法撤销。",
                        scanned_checked[0].file_count
                    );
                    return Some(build_confirm_dialog("清空回收站", "永久清空", &text, ctx));
                }
                let mut lines = vec![format!("本次处理 {count} 项，预估大小 {total}。")];
                let omitted = self.checked_ids.len().saturating_sub(count);
                if omitted > 0 {
                    lines.push(format!(
                        "另有 {omitted} 项无可清理文件、权限不足或需要先处理异常。"
                    ));
                }
                if scanned_checked.iter().any(|i| {
                    !matches!(
                        i.id.as_str(),
                        "win_winsxs" | "win_old_pnp_drivers" | "app_sqlite_vacuum"
                    )
                }) {
                    lines.push(if self.use_recycle_bin {
                        "普通文件移入回收站，清空前可能仍占用磁盘空间。".into()
                    } else {
                        "普通文件将永久删除，无法从回收站恢复。".into()
                    });
                }
                if scanned_checked.iter().any(|i| i.id == "win_winsxs") {
                    lines
                        .push("• DISM 将清理被替代组件，过程可能持续数分钟，不经过回收站。".into());
                }
                if scanned_checked.iter().any(|i| i.id == "app_sqlite_vacuum") {
                    lines.push("• 将直接压缩数据库。请先关闭浏览器和编辑器。".into());
                }
                if scanned_checked.iter().any(|i| i.id == "gpu_shaders") {
                    lines.push("• 已包含“着色器缓存”，清理后首次运行游戏将重新编译着色器。".to_string());
                }
                if scanned_checked.iter().any(|i| i.id == "win_old_pnp_drivers") {
                    lines.push("• 已包含“冗余第三方驱动包”，将通过 pnputil 移除未绑定设备的旧 OEM 驱动。".to_string());
                }
                if scanned_checked.iter().any(|i| i.id == "win_windows_old") {
                    lines.push(
                        "• 已包含“Windows.old”，清理后无法再回滚至上一版本系统。".to_string(),
                    );
                }
                Some(build_confirm_dialog(
                    "核对清理范围",
                    if self.use_recycle_bin {
                        "确认清理"
                    } else {
                        "确认执行"
                    },
                    &lines.join("\n"),
                    ctx,
                ))
            }
            ConfirmAction::RestoreWinsxsHealth => {
                let text = "Windows 组件存储可能存在异常，将执行：\nDISM /Online /Cleanup-Image /RestoreHealth\n\n• 过程可能需要联网通过 Windows Update 校验恢复缺失清单，耗时约 3–10 分钟。\n• 完成后请重新点击“扫描选中项”检查 WinSxS。";
                Some(build_confirm_dialog("修复组件存储", "开始修复", text, ctx))
            }
            ConfirmAction::RecycleSpaceFile { path, name, bytes } => {
                let text = format!(
                    "确定将以下大文件移入 Windows 回收站？\n\n文件名：{name}\n占用大小：{}\n完整路径：{path}",
                    format_bytes(*bytes)
                );
                Some(build_confirm_dialog("大文件移入回收站", "移入回收站", &text, ctx))
            }
        }
    }

    pub(super) fn render(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> Vec<View> {
        let mut out = Vec::new();
        let elev_badge = if win32::is_elevated() {
            "管理员模式"
        } else {
            "标准权限（系统项受限）"
        };

        let tab_bar = Grid::new()
            .columns([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
            .column_spacing(10.0)
            .children((
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(6.0)
                    .grid_column(0)
                    .children((
                        hand_btn_wide(
                            "垃圾清理",
                            self.tab == CleanerTab::Clean,
                            true,
                            96.0,
                            ctx.message(MainMsg::Cleaner(CleanerMsg::SwitchTab(0))),
                        ),
                        hand_btn_wide(
                            "大文件与空间分析",
                            self.tab == CleanerTab::Space,
                            true,
                            132.0,
                            ctx.message(MainMsg::Cleaner(CleanerMsg::SwitchTab(1))),
                        ),
                        hand_btn_wide(
                            "全面扫描",
                            false,
                            self.tab == CleanerTab::Clean
                                && !self.scanning
                                && !self.busy
                                && !self.space_scanning,
                            86.0,
                            ctx.message(MainMsg::Cleaner(CleanerMsg::StartScan(true))),
                        ),
                        hand_btn_wide(
                            if self.collapsed_cats.is_empty() {
                                "全部折叠"
                            } else {
                                "全部展开"
                            },
                            false,
                            self.tab == CleanerTab::Clean
                                && !self.scanning
                                && !self.busy
                                && !self.space_scanning,
                            86.0,
                            ctx.message(MainMsg::Cleaner(CleanerMsg::SelectPreset("collapse"))),
                        ),
                        hand_btn_wide(
                            if self.results_only {
                                "显示全部"
                            } else {
                                "只看结果"
                            },
                            self.results_only,
                            self.tab == CleanerTab::Clean
                                && !self.scanning
                                && !self.busy
                                && (self.results_only
                                    || self.report.items.iter().any(|i| i.scanned)),
                            86.0,
                            ctx.message(MainMsg::Cleaner(CleanerMsg::ToggleResults)),
                        ),
                    )),
                TextBlock::new()
                    .text(elev_badge)
                    .font_size(12.0)
                    .foreground(if win32::is_elevated() {
                        c.accent
                    } else {
                        c.secondary
                    })
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(2),
            ));
        out.push(tab_bar.into());

        match self.tab {
            CleanerTab::Clean => out.extend(self.render_clean_tab(ctx, c)),
            CleanerTab::Space => out.extend(self.render_space_tab(ctx, c)),
        }
        out
    }

    fn render_clean_tab(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> Vec<View> {
        let mut out = Vec::new();
        let ready_count = self.ready_items().len();
        let is_locked = self.scanning || self.busy || self.space_scanning;
        let unscanned_cnt = self.unscanned_count();
        let can_clean = !is_locked && ready_count > 0 && unscanned_cnt == 0;
        let bin_only = self.checked_ids.contains(BIN);
        let selected = self.checked_ids.len();
        let total = self.report.items.len();
        let summary = Grid::new()
            .columns([
                GridLength::Star(1.0),
                GridLength::Star(1.0),
                GridLength::Star(1.0),
            ])
            .column_spacing(10.0)
            .children((
                stat_tile("已选项目", &format!("{selected} / {total}"), c, 0),
                stat_tile(
                    "可执行项目 · 预估大小",
                    &format!(
                        "{ready_count} 项 · {}",
                        format_bytes(self.selected_reclaimable_bytes())
                    ),
                    c,
                    1,
                ),
                stat_tile(
                    "系统盘可用",
                    &format_bytes(self.report.system_drive_free_bytes),
                    c,
                    2,
                ),
            ));
        out.push(summary.into());
        let mut progress: Vec<View> = vec![TextBlock::new()
            .text(&self.status_text)
            .text_wrapping(TextWrapping::Wrap)
            .font_size(12.5)
            .foreground(c.secondary)
            .into()];
        if self.scanning || self.busy {
            progress.push(
                ProgressBar::new()
                    .minimum(0.0)
                    .maximum(100.0)
                    .value(self.progress_pct as f64)
                    .into(),
            );
        }
        out.push(StackPanel::new().spacing(6.0).children(progress).into());

        let elevated = win32::is_elevated();
        let toolbar_index = out.len();
        let mut tree_rows: Vec<View> = Vec::new();
        for &cat in CATEGORY_ORDER {
            let mut cat_items: Vec<&CleanItemReport> = self
                .report
                .items
                .iter()
                .filter(|i| {
                    i.category == cat
                        && (!self.results_only
                            || i.actionable(elevated)
                            || i.repair_suggested
                            || (i.id == "win_winsxs" && i.scanned))
                })
                .collect();
            if cat_items.is_empty() {
                continue;
            }
            cat_items.sort_by_key(|i| std::cmp::Reverse((i.repair_suggested, i.reclaimable_bytes)));
            let collapsed = self.collapsed_cats.contains(cat);
            let checked_cnt = cat_items
                .iter()
                .filter(|i| self.checked_ids.contains(&i.id))
                .count();
            let scanned_cnt = cat_items.iter().filter(|i| i.scanned).count();
            let selectable = cat_items.iter().filter(|i| !manual_only(&i.id)).count();
            let cat_checked = Some(
                selectable > 0
                    && cat_items
                        .iter()
                        .filter(|i| !manual_only(&i.id))
                        .all(|i| self.checked_ids.contains(&i.id)),
            );
            let cat_bytes = cat_items
                .iter()
                .fold(0u64, |sum, i| sum.saturating_add(i.reclaimable_bytes));
            let cat_scanning = cat_items.iter().any(|i| i.status_text == "扫描中…");
            let cat_status = if cat_items.iter().any(|i| i.repair_suggested) {
                "建议修复".to_owned()
            } else if cat_scanning {
                "扫描中…".to_string()
            } else if scanned_cnt == 0 {
                "未扫描".to_string()
            } else if cat_bytes > 0 {
                format_bytes(cat_bytes)
            } else {
                "0 B".to_string()
            };

            let cat_for_collapse = cat.to_string();
            let cat_for_check = cat.to_string();
            let group_row = Border::new()
                .padding(Thickness::new(8.0, 7.0, 12.0, 7.0))
                .content(
                    Grid::new()
                        .columns([
                            GridLength::Auto,
                            GridLength::Auto,
                            GridLength::Star(1.0),
                            GridLength::Auto,
                        ])
                        .column_spacing(6.0)
                        .children((
                            hand_wrap(
                                Button::new()
                                    .style(ButtonStyle::Subtle)
                                    .width(24.0)
                                    .height(24.0)
                                    .padding(Thickness::uniform(0.0))
                                    .content(
                                        FontIcon::new()
                                            .glyph(if collapsed { "\u{E76C}" } else { "\u{E70D}" })
                                            .font_size(10.0)
                                            .foreground(c.secondary),
                                    )
                                    .on_click(ctx.message(MainMsg::Cleaner(
                                        CleanerMsg::ToggleCollapse(cat_for_collapse),
                                    ))),
                            )
                            .grid_column(0)
                            .vertical_alignment(VerticalAlignment::Center),
                            hand_wrap(
                                CheckBox::new()
                                    .min_width(0.0)
                                    .width(22.0)
                                    .is_enabled(!is_locked && selectable > 0)
                                    .is_checked(cat_checked)
                                    .on_is_checked_changed(ctx.callback(move |val: Option<bool>| {
                                        MainMsg::Cleaner(CleanerMsg::SetCategoryChecked {
                                            category: cat_for_check.clone(),
                                            checked: val == Some(true),
                                        })
                                    })),
                            )
                            .grid_column(1)
                            .vertical_alignment(VerticalAlignment::Center),
                            TextBlock::new()
                                .text(format!("{cat}  {checked_cnt}/{}", cat_items.len()))
                                .font_size(13.5)
                                .font_weight(FontWeight::SEMI_BOLD)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(2),
                            TextBlock::new()
                                .text(cat_status)
                                .font_size(12.5)
                                .foreground(if cat_bytes > 0 { c.accent } else { c.tertiary })
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(3),
                        )),
                );
            tree_rows.push(group_row.into());

            if !collapsed {
                for item in cat_items {
                    let checked = self.checked_ids.contains(&item.id);
                    let selected = self.selected_id.as_deref() == Some(item.id.as_str());
                    let id_for_check = item.id.clone();
                    let id_for_select = item.id.clone();
                    let status = if item.scanned && item.requires_admin && !elevated {
                        "需管理员".to_string()
                    } else if !item.scanned && item.status_text == "未扫描" && manual_only(&item.id)
                    {
                        "单独勾选".to_string()
                    } else if item.status_text.is_empty() {
                        format_bytes(item.reclaimable_bytes)
                    } else {
                        item.status_text.clone()
                    };
                    let highlight = item.repair_suggested
                        || status == "建议清理"
                        || status.starts_with("可释放")
                        || item.reclaimable_bytes > 0;

                    let row = Border::new()
                        .padding(Thickness::new(34.0, 2.0, 10.0, 2.0))
                        .corner_radius(4.0)
                        .background(if selected {
                            Brush::Theme(ThemeBrush::CardBackground)
                        } else {
                            Brush::Solid(Color {
                                a: 0,
                                r: 0,
                                g: 0,
                                b: 0,
                            })
                        })
                        .content(
                            Grid::new()
                                .columns([GridLength::Auto, GridLength::Star(1.0)])
                                .column_spacing(6.0)
                                .children((
                                    hand_wrap(
                                        CheckBox::new()
                                            .min_width(0.0)
                                            .width(22.0)
                                            .is_enabled(!is_locked)
                                            .is_checked(Some(checked))
                                            .on_is_checked_changed(ctx.callback(
                                                move |val: Option<bool>| {
                                                    MainMsg::Cleaner(CleanerMsg::SetItemChecked {
                                                        id: id_for_check.clone(),
                                                        checked: val == Some(true),
                                                    })
                                                },
                                            )),
                                    )
                                    .grid_column(0)
                                    .vertical_alignment(VerticalAlignment::Center),
                                    hand_wrap(
                                        Button::new()
                                            .style(ButtonStyle::Subtle)
                                            .horizontal_alignment(HorizontalAlignment::Stretch)
                                            .horizontal_content_alignment(
                                                HorizontalAlignment::Stretch,
                                            )
                                            .padding(Thickness::xy(8.0, 5.0))
                                            .on_click(ctx.message(MainMsg::Cleaner(
                                                CleanerMsg::SelectItem(id_for_select),
                                            )))
                                            .content(
                                                Grid::new()
                                                    .columns([
                                                        GridLength::Star(1.0),
                                                        GridLength::Auto,
                                                    ])
                                                    .column_spacing(12.0)
                                                    .children((
                                                        TextBlock::new()
                                                            .text(&item.title)
                                                            .text_wrapping(TextWrapping::Wrap)
                                                            .font_size(13.0)
                                                            .vertical_alignment(
                                                                VerticalAlignment::Center,
                                                            )
                                                            .grid_column(0),
                                                        TextBlock::new()
                                                            .text(status)
                                                            .font_size(12.0)
                                                            .foreground(if highlight {
                                                                c.accent
                                                            } else {
                                                                c.secondary
                                                            })
                                                            .vertical_alignment(
                                                                VerticalAlignment::Center,
                                                            )
                                                            .grid_column(1),
                                                    )),
                                            ),
                                    )
                                    .grid_column(1),
                                )),
                        );
                    tree_rows.push(row.into());
                }
            }
            tree_rows.push(Border::new().height(1.0).background(c.divider).into());
        }

        if tree_rows.is_empty() {
            tree_rows.push(
                TextBlock::new()
                    .text("本次扫描没有可执行的项目。点击“显示全部”查看各项状态。")
                    .margin(Thickness::uniform(14.0))
                    .text_wrapping(TextWrapping::Wrap)
                    .foreground(c.secondary)
                    .into(),
            );
        }

        let left_pane = Border::new()
            .background(Brush::Theme(ThemeBrush::CardBackground))
            .border_brush(Brush::Theme(ThemeBrush::CardStroke))
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(8.0)
            .max_height(400.0)
            .grid_column(0)
            .content(
                ScrollViewer::new()
                    .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
                    .content(StackPanel::new().spacing(1.0).children(tree_rows)),
            );

        let right_pane = Border::new()
            .background(Brush::Theme(ThemeBrush::CardBackground))
            .border_brush(Brush::Theme(ThemeBrush::CardStroke))
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(8.0)
            .max_height(400.0)
            .padding(Thickness::new(16.0, 14.0, 16.0, 14.0))
            .vertical_alignment(VerticalAlignment::Stretch)
            .grid_column(1)
            .content(
                ScrollViewer::new()
                    .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
                    .content(self.render_detail_panel(ctx, c)),
            );

        out.push(
            Grid::new()
                .columns([GridLength::Star(1.65), GridLength::Star(1.0)])
                .column_spacing(12.0)
                .children((left_pane, right_pane))
                .into(),
        );

        let recycle_opt = hand_wrap(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .vertical_alignment(VerticalAlignment::Center)
                .children((
                    CheckBox::new()
                        .min_width(0.0)
                        .width(22.0)
                        .is_enabled(!is_locked && !bin_only)
                        .is_checked(Some(self.use_recycle_bin && !bin_only))
                        .on_is_checked_changed(ctx.callback(|val: Option<bool>| {
                            MainMsg::Cleaner(CleanerMsg::ToggleRecycleBin(val == Some(true)))
                        })),
                    TextBlock::new()
                        .text(if bin_only {
                            "永久清空"
                        } else {
                            "移入回收站"
                        })
                        .font_size(12.5)
                        .foreground(c.secondary)
                        .vertical_alignment(VerticalAlignment::Center),
                )),
        );

        let scan_label = if self.scanning {
            "扫描中…".to_string()
        } else if unscanned_cnt > 0 && !self.checked_ids.is_empty() {
            if unscanned_cnt < selected {
                format!("补扫新增 ({unscanned_cnt})")
            } else {
                format!("扫描选中项 ({selected})")
            }
        } else {
            "重新扫描".to_string()
        };
        let has_scanned = self.report.items.iter().any(|i| i.scanned);

        let action_bar = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .children((
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(6.0)
                    .grid_column(0)
                    .children((
                        hand_btn(
                            "全不选",
                            false,
                            !is_locked,
                            ctx.message(MainMsg::Cleaner(CleanerMsg::SelectPreset("none"))),
                        ),
                        hand_btn(
                            "推荐",
                            false,
                            !is_locked,
                            ctx.message(MainMsg::Cleaner(CleanerMsg::SelectPreset("default"))),
                        ),
                        hand_btn(
                            "常规全选",
                            false,
                            !is_locked,
                            ctx.message(MainMsg::Cleaner(CleanerMsg::SelectPreset("all"))),
                        ),
                        hand_btn(
                            "选可清",
                            false,
                            !is_locked && has_scanned,
                            ctx.message(MainMsg::Cleaner(CleanerMsg::SelectPreset("found"))),
                        ),
                        hand_btn(
                            "清空结果",
                            false,
                            !is_locked,
                            ctx.message(MainMsg::Cleaner(CleanerMsg::SelectPreset("reset"))),
                        ),
                    )),
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(10.0)
                    .grid_column(1)
                    .children((
                        recycle_opt,
                        if self.scanning || self.busy {
                            hand_btn_wide(
                                "取消",
                                false,
                                true,
                                68.0,
                                ctx.message(MainMsg::Cleaner(CleanerMsg::CancelCurrent)),
                            )
                        } else {
                            hand_btn_wide(
                                &scan_label,
                                !can_clean,
                                !is_locked && !self.checked_ids.is_empty(),
                                116.0,
                                ctx.message(MainMsg::Cleaner(CleanerMsg::StartScan(false))),
                            )
                        },
                        hand_btn_wide(
                            if self.busy {
                                "清理中…"
                            } else if bin_only {
                                "清空回收站"
                            } else {
                                "清理选中项"
                            },
                            can_clean,
                            can_clean,
                            98.0,
                            ctx.message(MainMsg::Cleaner(CleanerMsg::RequestClean)),
                        ),
                    )),
            ));

        out.insert(toolbar_index, action_bar.into());
        out.push(
            TextBlock::new()
                .text(if bin_only {
                    "清空回收站需单独执行。勾选其他项目会退出清空模式。".to_owned()
                } else if unscanned_cnt > 0 && !is_locked {
                    format!("还有 {unscanned_cnt} 项待扫描。批量选择不包含需单独勾选的项目。")
                } else {
                    "移入回收站仅适用于普通文件。组件维护、驱动移除和数据库整理会单独提示。"
                        .to_owned()
                })
                .text_wrapping(TextWrapping::Wrap)
                .font_size(12.0)
                .foreground(c.secondary)
                .into(),
        );
        out
    }

    fn render_space_tab(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> Vec<View> {
        let mut out = Vec::new();
        let target_btns: Vec<View> = self
            .space_targets
            .iter()
            .map(|(root, label)| {
                let selected = root.eq_ignore_ascii_case(&self.space_target_root);
                hand_btn_wide(
                    label,
                    selected,
                    !self.space_scanning && !self.busy && !self.scanning,
                    96.0,
                    ctx.message(MainMsg::Cleaner(CleanerMsg::SelectSpaceTarget(root.clone()))),
                )
            })
            .collect();

        let top_controls = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .column_spacing(10.0)
            .children((
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(6.0)
                    .grid_column(0)
                    .children(target_btns),
                Border::new()
                    .grid_column(1)
                    .vertical_alignment(VerticalAlignment::Center)
                    .content(if self.space_scanning {
                        hand_btn_wide(
                            "取消分析",
                            false,
                            true,
                            118.0,
                            ctx.message(MainMsg::Cleaner(CleanerMsg::CancelCurrent)),
                        )
                    } else {
                        hand_btn_wide(
                            "开始分析空间",
                            true,
                            !self.space_scanning && !self.busy && !self.scanning,
                            118.0,
                            ctx.message(MainMsg::Cleaner(CleanerMsg::StartSpaceAnalysis)),
                        )
                    }),
            ));

        let bar = ProgressBar::new()
            .minimum(0.0)
            .maximum(100.0)
            .value(self.space_progress_pct as f64);

        out.push(
            Border::new()
                .background(Brush::Theme(ThemeBrush::CardBackground))
                .border_brush(Brush::Theme(ThemeBrush::CardStroke))
                .border_thickness(Thickness::uniform(1.0))
                .corner_radius(8.0)
                .padding(Thickness::xy(14.0, 10.0))
                .content(
                    StackPanel::new()
                        .spacing(8.0)
                        .children((
                            top_controls,
                            TextBlock::new()
                                .text(&self.space_status_text)
                                .font_size(12.5)
                                .foreground(c.secondary),
                            bar,
                        )),
                )
                .into(),
        );

        let Some(ref rep) = self.space_report else {
            out.push(
                Border::new()
                    .background(Brush::Theme(ThemeBrush::CardBackground))
                    .border_brush(Brush::Theme(ThemeBrush::CardStroke))
                    .border_thickness(Thickness::uniform(1.0))
                    .corner_radius(8.0)
                    .padding(Thickness::xy(18.0, 28.0))
                    .content(
                        TextBlock::new()
                            .text("上方选择需要体检的盘符或用户目录，点击“开始分析空间”即可并发统计 Top 15 大目录、Top 20 大文件，以及休眠文件 / 虚拟内存 / CompactOS / 回收站等系统占用。")
                            .font_size(13.0)
                            .foreground(c.secondary)
                            .text_wrapping(TextWrapping::Wrap),
                    )
                    .into(),
            );
            return out;
        };

        // System Footprint 4-card overview
        let fp = &rep.footprint;
        let used = fp.total_bytes.saturating_sub(fp.free_bytes);
        let footprint_row = Grid::new()
            .columns([
                GridLength::Star(1.0),
                GridLength::Star(1.0),
                GridLength::Star(1.0),
                GridLength::Star(1.0),
            ])
            .column_spacing(8.0)
            .children((
                stat_tile(
                    "目标卷可用 / 已用",
                    &format!("{} / {}", format_bytes(fp.free_bytes), format_bytes(used)),
                    c,
                    0,
                ),
                stat_tile(
                    "休眠 / 分页文件",
                    &format!(
                        "{} / {}",
                        format_bytes(fp.hiberfil_bytes),
                        format_bytes(fp.pagefile_bytes)
                    ),
                    c,
                    1,
                ),
                stat_tile(
                    "CompactOS / 组件状态",
                    &format!(
                        "{} · {}",
                        fp.compact_os_note,
                        if fp.winsxs_corrupt { "CBS异常" } else { "正常" }
                    ),
                    c,
                    2,
                ),
                stat_tile(
                    "系统回收站占用",
                    &format_bytes(fp.recycle_bin_bytes),
                    c,
                    3,
                ),
            ));
        out.push(footprint_row.into());

        // Top Dirs (left) + Top Files (right)
        let dir_rows: Vec<View> = rep
            .top_dirs
            .iter()
            .map(|d| render_dir_hog_row(d, ctx, c))
            .collect();
        let file_rows: Vec<View> = rep
            .top_files
            .iter()
            .map(|f| {
                render_file_hog_row(
                    f,
                    ctx,
                    c,
                    !self.busy && !self.scanning && !self.space_scanning,
                )
            })
            .collect();

        let dir_pane = Border::new()
            .background(Brush::Theme(ThemeBrush::CardBackground))
            .border_brush(Brush::Theme(ThemeBrush::CardStroke))
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(8.0)
            .max_height(330.0)
            .padding(Thickness::xy(12.0, 10.0))
            .grid_column(0)
            .content(
                StackPanel::new().spacing(8.0).children((
                    TextBlock::new()
                        .text("大目录排行 (Top 15)")
                        .font_size(14.0)
                        .font_weight(FontWeight::SEMI_BOLD)
                        .foreground(c.accent),
                    ScrollViewer::new()
                        .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
                        .max_height(275.0)
                        .content(StackPanel::new().spacing(8.0).children(dir_rows)),
                )),
            );

        let file_pane = Border::new()
            .background(Brush::Theme(ThemeBrush::CardBackground))
            .border_brush(Brush::Theme(ThemeBrush::CardStroke))
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(8.0)
            .max_height(330.0)
            .padding(Thickness::xy(12.0, 10.0))
            .grid_column(1)
            .content(
                StackPanel::new().spacing(8.0).children((
                    TextBlock::new()
                        .text("大文件排行 (Top 20, >=10 MiB)")
                        .font_size(14.0)
                        .font_weight(FontWeight::SEMI_BOLD)
                        .foreground(c.accent),
                    ScrollViewer::new()
                        .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
                        .max_height(275.0)
                        .content(StackPanel::new().spacing(8.0).children(file_rows)),
                )),
            );

        out.push(
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Star(1.25)])
                .column_spacing(12.0)
                .children((dir_pane, file_pane))
                .into(),
        );
        out
    }

    fn selected_reclaimable_bytes(&self) -> u64 {
        self.ready_items()
            .iter()
            .fold(0u64, |sum, i| sum.saturating_add(i.reclaimable_bytes))
    }

    fn render_detail_panel(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> View {
        let item = self
            .selected_id
            .as_deref()
            .and_then(|id| self.report.items.iter().find(|i| i.id == id))
            .or_else(|| self.report.items.first());

        let Some(item) = item else {
            return TextBlock::new()
                .text("请在左侧选择任意清理项目查看详情。")
                .font_size(13.0)
                .foreground(c.secondary)
                .into();
        };

        let desc = if item.description.is_empty() {
            item.action_hint.as_str()
        } else {
            item.description.as_str()
        };

        let mut detail_lines = Vec::new();
        if item.id == BIN {
            detail_lines.push("勾选回收站会取消其他选择，执行后无法撤销。".into());
        } else if manual_only(&item.id) {
            detail_lines.push("此项需单独勾选。".into());
        }
        if item.requires_admin {
            detail_lines.push("此项需要管理员权限。".to_string());
        }
        if item.id == "win_winsxs" {
            detail_lines.push(format!("当前状态：{}", item.status_text));
        } else if item.file_count > 0 || item.reclaimable_bytes > 0 {
            detail_lines.push(format!(
                "统计结果：{} 个对象，约 {}",
                item.file_count,
                format_bytes(item.reclaimable_bytes)
            ));
        } else if !item.status_text.is_empty() {
            detail_lines.push(format!("当前状态：{}", item.status_text));
        }
        if item.hardlink_skipped_bytes > 0 {
            detail_lines.push(format!(
                "硬链接去重排除：{}",
                format_bytes(item.hardlink_skipped_bytes)
            ));
        }
        if let Some(ref proc_name) = item.locked_by {
            detail_lines.push(format!(
                "占用提示：检测到 {proc_name} 正在运行，清理时将自动跳过锁定文件。"
            ));
        }
        if !item.side_effect_note.is_empty() {
            detail_lines.push(format!("注意事项：{}", item.side_effect_note));
        }

        let mut children: Vec<View> = vec![
            TextBlock::new()
                .text(&item.title)
                .font_size(15.0)
                .font_weight(FontWeight::SEMI_BOLD)
                .foreground(c.accent)
                .into(),
            TextBlock::new()
                .text(desc.to_owned())
                .font_size(13.0)
                .text_wrapping(TextWrapping::Wrap)
                .into(),
            TextBlock::new()
                .text("处理说明")
                .font_size(15.0)
                .font_weight(FontWeight::SEMI_BOLD)
                .foreground(c.accent)
                .margin(Thickness::new(0.0, 8.0, 0.0, 0.0))
                .into(),
            TextBlock::new()
                .text(detail_lines.join("\n"))
                .font_size(12.5)
                .foreground(c.secondary)
                .text_wrapping(TextWrapping::Wrap)
                .into(),
        ];

        if item.id == "win_winsxs" && item.repair_suggested && win32::is_elevated() {
            children.push(hand_btn_wide(
                "修复组件存储",
                true,
                !self.scanning && !self.busy && !self.space_scanning,
                168.0,
                ctx.message(MainMsg::Cleaner(CleanerMsg::RequestRestoreHealth)),
            ));
        }

        if !item.sample_paths.is_empty() {
            if let Some(first_path) = item.sample_paths.iter().find_map(|s| extract_sample_path(s))
            {
                children.push(hand_btn_wide(
                    "定位首位样本",
                    false,
                    !self.scanning && !self.busy,
                    120.0,
                    ctx.message(MainMsg::Cleaner(CleanerMsg::RevealSpacePath(
                        first_path.to_string(),
                    ))),
                ));
            }
            children.push(
                TextBlock::new()
                    .text(format!(
                        "体积前列样本：\n{}",
                        item.sample_paths
                            .iter()
                            .take(8)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("\n")
                    ))
                    .font_size(11.5)
                    .foreground(c.tertiary)
                    .text_wrapping(TextWrapping::Wrap)
                    .margin(Thickness::new(0.0, 4.0, 0.0, 0.0))
                    .into(),
            );
        }

        StackPanel::new().spacing(8.0).children(children).into()
    }
}

fn stat_tile(label: &str, value: &str, c: UiColors, col: i32) -> View {
    Border::new()
        .background(Brush::Theme(ThemeBrush::CardBackground))
        .border_brush(Brush::Theme(ThemeBrush::CardStroke))
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(6.0)
        .padding(Thickness::xy(10.0, 8.0))
        .grid_column(col)
        .content(
            StackPanel::new().spacing(3.0).children((
                TextBlock::new()
                    .text(label.to_string())
                    .font_size(11.5)
                    .foreground(c.secondary),
                TextBlock::new()
                    .text(value.to_string())
                    .font_size(13.0)
                    .font_weight(FontWeight::SEMI_BOLD)
                    .foreground(c.accent),
            )),
        )
        .into()
}

fn render_dir_hog_row(d: &SpaceHogEntry, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> View {
    let header = Grid::new()
        .columns([GridLength::Star(1.0), GridLength::Auto, GridLength::Auto])
        .column_spacing(8.0)
        .children((
            TextBlock::new()
                .text(&d.name)
                .font_size(12.5)
                .font_weight(FontWeight::SEMI_BOLD)
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(0),
            TextBlock::new()
                .text(format!("{} ({:.1}%)", format_bytes(d.bytes), d.share_pct))
                .font_size(12.0)
                .foreground(c.accent)
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(1),
            hand_wrap(
                Button::new()
                    .style(ButtonStyle::Subtle)
                    .padding(Thickness::xy(6.0, 2.0))
                    .height(24.0)
                    .content("打开")
                    .on_click(ctx.message(MainMsg::Cleaner(CleanerMsg::RevealSpacePath(
                        d.path.clone(),
                    )))),
            )
            .grid_column(2),
        ));
    let bar = ProgressBar::new()
        .minimum(0.0)
        .maximum(100.0)
        .value(f64::from(d.share_pct).clamp(0.0, 100.0));
    StackPanel::new().spacing(3.0).children((header, bar)).into()
}

fn render_file_hog_row(
    f: &SpaceHogEntry,
    ctx: &mut ViewContext<MainWindow>,
    c: UiColors,
    enabled: bool,
) -> View {
    Grid::new()
        .columns([
            GridLength::Star(1.0),
            GridLength::Auto,
            GridLength::Auto,
            GridLength::Auto,
        ])
        .column_spacing(6.0)
        .children((
            StackPanel::new()
                .spacing(1.0)
                .grid_column(0)
                .children((
                    TextBlock::new()
                        .text(&f.name)
                        .font_size(12.5)
                        .font_weight(FontWeight::SEMI_BOLD),
                    TextBlock::new()
                        .text(truncate_middle(&f.path, 52))
                        .font_size(11.0)
                        .foreground(c.tertiary),
                )),
            TextBlock::new()
                .text(format_bytes(f.bytes))
                .font_size(12.0)
                .foreground(c.accent)
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(1),
            hand_wrap(
                Button::new()
                    .style(ButtonStyle::Subtle)
                    .padding(Thickness::xy(6.0, 2.0))
                    .height(26.0)
                    .content("定位")
                    .on_click(ctx.message(MainMsg::Cleaner(CleanerMsg::RevealSpacePath(
                        f.path.clone(),
                    )))),
            )
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(2),
            hand_wrap(
                Button::new()
                    .style(ButtonStyle::Subtle)
                    .padding(Thickness::xy(6.0, 2.0))
                    .height(26.0)
                    .is_enabled(enabled && f.can_recycle())
                    .content("回收")
                    .on_click(ctx.message(MainMsg::Cleaner(
                        CleanerMsg::RequestRecycleSpaceFile {
                            path: f.path.clone(),
                            name: f.name.clone(),
                            bytes: f.bytes,
                        },
                    ))),
            )
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(3),
        ))
        .into()
}

fn truncate_middle(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars || max_chars < 10 {
        return s.to_string();
    }
    let keep_head = max_chars / 3;
    let keep_tail = max_chars - keep_head - 3;
    let head: String = chars[..keep_head].iter().collect();
    let tail: String = chars[chars.len() - keep_tail..].iter().collect();
    format!("{head}...{tail}")
}

fn build_confirm_dialog(
    title: &str,
    primary_btn: &str,
    body: &str,
    ctx: &mut ViewContext<MainWindow>,
) -> ContentDialog {
    ContentDialog::new()
        .is_open(true)
        .title(title.to_string())
        .primary_button_text(primary_btn.to_string())
        .close_button_text("取消")
        .default_button(ContentDialogButton::Close)
        .content(
            TextBlock::new()
                .text(body.to_string())
                .font_size(13.5)
                .text_wrapping(TextWrapping::Wrap),
        )
        .on_closed(
            ctx.callback(|res: ContentDialogResult| {
                MainMsg::Cleaner(CleanerMsg::ConfirmDialogClosed(res))
            }),
        )
}

pub(super) fn hand_wrap(view: impl Into<View>) -> Border {
    Border::new()
        .pointer_cursor(InputSystemCursorShape::Hand)
        .content(view)
}

fn hand_btn(label: &str, accent: bool, enabled: bool, on_click: Callback<()>) -> View {
    hand_btn_wide(label, accent, enabled, 68.0, on_click)
}

pub(super) fn hand_btn_wide(
    label: &str,
    accent: bool,
    enabled: bool,
    min_w: f64,
    on_click: Callback<()>,
) -> View {
    hand_wrap(
        Button::new()
            .style(if accent {
                ButtonStyle::Accent
            } else {
                ButtonStyle::Default
            })
            .min_width(min_w)
            .height(32.0)
            .is_enabled(enabled)
            .content(label.to_string())
            .on_click(on_click),
    )
    .into()
}

pub fn format_bytes(bytes: u64) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_round_trip_preserves_explicit_empty_and_ignores_obsolete_ids() {
        let report = cleaner::preset_catalog_skeleton();
        let items = &report.items;
        for checked in [
            vec![],
            vec!["win_winsxs".to_owned(), "dev_gradle".to_owned()],
        ] {
            let json = serde_json::to_string(&CleanerPreferences {
                checked: checked.clone(),
                use_recycle_bin: false,
            })
            .unwrap();
            let (ids, bin) = CleanerPreferences::load(items, Some(&json));
            assert_eq!(ids, checked.into_iter().collect());
            assert!(!bin);
            assert!(!json.contains("sample_paths"));
        }
        let (ids, bin) = CleanerPreferences::load(
            items,
            Some(
                r#"{"checked":["old_rule","win_user_temp","win_recycle_bin"],"use_recycle_bin":true}"#,
            ),
        );
        assert!(bin);
        assert_eq!(ids, HashSet::from(["win_user_temp".into()]));
        let fallback = CleanerPreferences::load(items, Some("broken"));
        assert_eq!(fallback, (recommended(items), true));
    }

    #[test]
    fn bulk_choices_never_empty_the_bin_or_run_manual_maintenance() {
        let report = cleaner::preset_catalog_skeleton();
        let mut ids = recommended(&report.items);
        assert!(ids.contains("win_user_temp"));
        assert!(ids.iter().all(|id| !manual_only(id)));
        set_choice(&mut ids, BIN, true);
        assert_eq!(ids, HashSet::from([BIN.to_owned()]));
        set_choice(&mut ids, "win_user_temp", true);
        assert!(!ids.contains(BIN));
        assert!(report
            .items
            .iter()
            .all(|i| CATEGORY_ORDER.contains(&i.category.as_str())));
        assert!(report.items.iter().all(|i| !i.actionable(true)));
    }

    #[test]
    fn sample_path_extraction_and_incremental_scan_behave_safely() {
        assert_eq!(
            extract_sample_path(r"[12.3 MB] C:\Users\me\AppData\Local\Temp\foo.tmp"),
            Some(r"C:\Users\me\AppData\Local\Temp\foo.tmp")
        );
        assert_eq!(
            extract_sample_path(r"D:\Cache\item.bin"),
            Some(r"D:\Cache\item.bin")
        );
        assert_eq!(extract_sample_path("无可用路径说明"), None);

        let mut st = CleanerState::default();
        st.checked_ids = HashSet::from(["win_user_temp".into(), "dev_cargo".into()]);
        if let Some(it) = st.report.items.iter_mut().find(|i| i.id == "win_user_temp") {
            it.scanned = true;
            it.reclaimable_bytes = 1024;
            it.file_count = 1;
        }
        let (batch, inc) = st.scan_batch(false);
        assert!(inc);
        assert_eq!(batch, vec!["dev_cargo".to_string()]);
        assert!(!actionable_found(&st.report.items, true).contains(BIN));
    }
}
