//! Security Center: native Fluent console for Windows Security Center & Microsoft Defender.
//! Zero bundled antivirus engine, zero background polling when hidden or off-page.
#[path = "security_query.rs"]
mod query;

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Local};
use windows_reactor::*;

use super::components::{
    compact_btn, grouped_card, grouped_card_with_dividers, hand_btn_wide, hand_wrap,
    section_title, UiColors,
};
use super::main_window::{MainMsg, MainWindow};
use crate::features::popup_blocker::{self, PopupSummary, PopupSummaryError};
use crate::features::security::defender::{
    self, DefenderOverview, DefenderRunningMode, DefenderThreat, ExclusionKind, PreferencePatch,
    QuarantineItem, ScanKind, ScanOutcome,
};
use crate::features::security::firewall::{self, FirewallProfile, FirewallStatus};
use crate::features::security::{
    self, AvHealth, ProviderHealthSummary, QueryError, RegisteredSecurityProducts,
};
use crate::i18n::{t, tf};
use crate::native::win32;
use query::{Finish, Query};

const CACHE_TTL: Duration = Duration::from_secs(60);
const FOCUS_REFRESH_TTL: Duration = Duration::from_secs(5);
const UI_TIMEOUT: Duration = Duration::from_secs(8);
const MAPS_OPTIONS: &[&str] = &["关闭", "基础云端保护", "高级云端保护"];
const SAMPLE_OPTIONS: &[&str] = &["总是提示", "自动发送安全样本", "从不发送", "自动发送所有样本"];
const PUA_OPTIONS: &[&str] = &["关闭", "拦截（推荐）", "仅审核模式"];
const EXCL_KIND_OPTIONS: &[&str] = &["文件夹 / 文件", "进程名称", "文件扩展名"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SecurityTab {
    #[default]
    Overview,
    History,
    Settings,
}

#[derive(Debug, Clone, Copy)]
pub enum SummaryError {
    Backend(PopupSummaryError),
    Timeout,
    WorkerUnavailable,
}

#[derive(Clone)]
pub struct SecurityBundle {
    pub providers: Result<ProviderHealthSummary, QueryError>,
    pub products: RegisteredSecurityProducts,
    pub defender: DefenderOverview,
    pub firewall: FirewallStatus,
}

#[derive(Clone)]
pub struct HistoryBundle {
    pub threats: Result<Vec<DefenderThreat>, String>,
    pub quarantine: Result<Vec<QuarantineItem>, String>,
}

#[derive(Clone)]
enum ActiveOp {
    Scan(String),
    UpdateSigs,
}

#[derive(Clone)]
enum ConfirmAction {
    RestoreQuarantine(String),
    AddExclusion { kind: ExclusionKind, value: String },
    DisableRealtime,
}

#[derive(Clone)]
pub enum SecurityMsg {
    SelectTab(SecurityTab),
    RefreshAll,
    RefreshHealth,
    RefreshSummary,
    EnsureSummary,
    BundleDone { id: u64, result: Result<SecurityBundle, QueryError> },
    WscDone {
        id: u64,
        providers: Result<ProviderHealthSummary, QueryError>,
        products: RegisteredSecurityProducts,
    },
    SummaryDone { id: u64, result: Result<PopupSummary, SummaryError> },
    BundleTimeout(u64),
    SummaryTimeout(u64),
    HistoryDone { id: u64, result: Result<HistoryBundle, String> },
    RefreshHistory,
    OpenUri(&'static str),
    StartQuickScan,
    StartFullScan,
    PickCustomScan { folder: bool },
    StartSigUpdate,
    CancelOp,
    OpDone { id: u64, label: String, outcome: Result<String, String>, is_warn: bool },
    SetMapsIdx(Option<usize>),
    SetSampleIdx(Option<usize>),
    SetPuaIdx(Option<usize>),
    PatchPref(PreferencePatch, String),
    ToggleFirewall { profile: FirewallProfile, enabled: bool },
    WriteDone { ok: Result<String, String> },
    SetExclKind(Option<usize>),
    EditExclDraft(String),
    PickExclFolder,
    RequestAddExclusion,
    RemoveExclusion { kind: ExclusionKind, value: String },
    RequestRestore(String),
    RequestDisableRealtime,
    ConfirmClosed(u64, ContentDialogResult),
    ToggleDriverScan(bool),
}

#[derive(Default)]
pub struct SecurityState {
    tab: SecurityTab,
    bundle: Query<SecurityBundle, QueryError>,
    wsc_fast: Option<(Result<ProviderHealthSummary, QueryError>, RegisteredSecurityProducts)>,
    wsc_seq: u64,
    summary: Query<PopupSummary, SummaryError>,
    bundle_timer: Option<ComponentTimer>,
    summary_timer: Option<ComponentTimer>,
    summary_debounce: Option<ComponentTimer>,
    history_loading: bool,
    history_seq: u64,
    history: Option<HistoryBundle>,
    op_seq: u64,
    op_active: Option<(u64, ActiveOp)>,
    op_cancel: Option<Arc<AtomicBool>>,
    op_worker: Option<JoinHandle<()>>,
    write_busy: bool,
    excl_kind: usize,
    excl_draft: String,
    confirm: Option<(u64, ConfirmAction)>,
    confirm_seq: u64,
    was_foreground: bool,
    rule_focus_ref: ElementRef<Button>,
    auto_scan_downloads: Arc<AtomicBool>,
}

impl SecurityState {
    pub(super) fn request_rule_focus(&self) -> bool {
        self.rule_focus_ref.request_focus()
    }

    pub(super) fn auto_scan_downloads(&self) -> Arc<AtomicBool> {
        self.auto_scan_downloads.clone()
    }

    pub(super) fn shutdown_scan(&mut self) {
        self.auto_scan_downloads.store(false, Ordering::Release);
        if let Some(c) = &self.op_cancel {
            c.store(true, Ordering::Release);
        }
        let deadline = Instant::now() + Duration::from_secs(4);
        if let Some(worker) = self.op_worker.take() {
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(30));
            }
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }

    pub fn enter(&mut self, ctx: &ComponentContext<MainWindow>) {
        self.was_foreground = win32::is_app_foreground();
        self.ensure_bundle_ttl(ctx, FOCUS_REFRESH_TTL);
        self.ensure_summary(ctx);
        if self.tab == SecurityTab::History && self.history.is_none() {
            self.start_history(ctx);
        }
    }

    pub fn foreground_changed(&mut self, now_fg: bool, ctx: &ComponentContext<MainWindow>) {
        if now_fg && !self.was_foreground {
            self.ensure_bundle_ttl(ctx, FOCUS_REFRESH_TTL);
            self.ensure_summary(ctx);
        }
        self.was_foreground = now_fg;
    }

    pub fn invalidate_summary(&mut self) {
        self.summary.invalidate();
    }

    pub fn queue_summary_refresh(&mut self, ctx: &ComponentContext<MainWindow>) {
        self.invalidate_summary();
        if self.summary_debounce.is_none() {
            self.summary_debounce = Some(ctx.set_timeout(
                Duration::from_millis(150),
                MainMsg::Security(SecurityMsg::EnsureSummary),
            ));
        }
    }

    pub fn window_shown(&mut self, ctx: &ComponentContext<MainWindow>) {
        self.ensure_bundle_ttl(ctx, FOCUS_REFRESH_TTL);
        self.ensure_summary(ctx);
    }

    pub fn ensure_summary(&mut self, ctx: &ComponentContext<MainWindow>) {
        self.summary_debounce.take();
        if self.summary.needs_refresh(Instant::now(), CACHE_TTL) {
            self.start_summary(ctx);
        }
    }

    fn ensure_bundle_ttl(&mut self, ctx: &ComponentContext<MainWindow>, ttl: Duration) {
        if self.bundle.needs_refresh(Instant::now(), ttl) {
            self.start_bundle(ctx);
        }
    }

    fn start_bundle(&mut self, ctx: &ComponentContext<MainWindow>) {
        let Some(id) = self.bundle.begin() else { return };
        self.wsc_seq = self.wsc_seq.wrapping_add(1);
        let wsc_id = self.wsc_seq;
        let done = ctx.completion();
        let spawn = thread::Builder::new()
            .name("md-sec-query".into())
            .spawn(move || {
                // Publish fast WSC antivirus health + IWSCProductList immediately (~12 ms)
                // without waiting on Defender PowerShell/WMI or firewall queries.
                let providers = security::query_all_providers();
                let products = security::query_registered_products();
                let _ = done.clone().complete(MainMsg::Security(SecurityMsg::WscDone {
                    id: wsc_id,
                    providers: providers.clone(),
                    products: products.clone(),
                }));
                // summarize_av_status reads Defender passive mode for a single enabled
                // non-Defender AV, and for Poor/Snoozed whenever Defender isn't the sole enabled AV.
                let av_health = providers.as_ref().ok().and_then(|p| p.antivirus);
                let need_passive_check = {
                    let mut it = products
                        .antivirus
                        .iter()
                        .filter(|p| p.enabled && !p.display_name.trim().is_empty());
                    let first = it.next();
                    let second = it.next();
                    let unique_is_defender =
                        matches!((first, second), (Some(p), None) if p.is_windows_defender());
                    (matches!(av_health, Some(AvHealth::Poor | AvHealth::Snoozed))
                        && !unique_is_defender)
                        || matches!((first, second), (Some(p), None) if !p.is_windows_defender())
                };
                let defender = if need_passive_check {
                    defender::query_overview()
                } else {
                    DefenderOverview::default()
                };
                let firewall = FirewallStatus::default();
                let _ = done.complete(MainMsg::Security(SecurityMsg::BundleDone {
                    id,
                    result: Ok(SecurityBundle {
                        providers,
                        products,
                        defender,
                        firewall,
                    }),
                }));
            });
        if spawn.is_err() {
            self.bundle
                .finish(id, Instant::now(), SystemTime::now(), Err(QueryError::Other));
        } else {
            self.bundle_timer = Some(ctx.set_timeout(
                UI_TIMEOUT,
                MainMsg::Security(SecurityMsg::BundleTimeout(id)),
            ));
        }
    }

    fn start_summary(&mut self, ctx: &ComponentContext<MainWindow>) {
        let Some(id) = self.summary.begin() else { return };
        let done = ctx.completion();
        let spawn = thread::Builder::new()
            .name("md-popup-summary".into())
            .spawn(move || {
                let result = popup_blocker::read_summary().map_err(SummaryError::Backend);
                let _ = done.complete(MainMsg::Security(SecurityMsg::SummaryDone { id, result }));
            });
        if spawn.is_err() {
            self.summary.finish(
                id,
                Instant::now(),
                SystemTime::now(),
                Err(SummaryError::WorkerUnavailable),
            );
        } else {
            self.summary_timer = Some(ctx.set_timeout(
                UI_TIMEOUT,
                MainMsg::Security(SecurityMsg::SummaryTimeout(id)),
            ));
        }
    }

    fn start_history(&mut self, ctx: &ComponentContext<MainWindow>) {
        if self.history_loading {
            return;
        }
        self.history_loading = true;
        self.history_seq = self.history_seq.wrapping_add(1);
        let id = self.history_seq;
        let done = ctx.completion();
        if thread::Builder::new()
            .name("md-sec-history".into())
            .spawn(move || {
                let threats = defender::query_threats();
                let quarantine = defender::query_quarantine_list();
                let _ = done.complete(MainMsg::Security(SecurityMsg::HistoryDone {
                    id,
                    result: Ok(HistoryBundle { threats, quarantine }),
                }));
            })
            .is_err()
        {
            self.history_loading = false;
        }
    }

    fn start_scan(&mut self, kind: ScanKind, label: String, ctx: &ComponentContext<MainWindow>) -> (Option<String>, Option<String>) {
        if self.op_active.is_some() {
            return (None, Some("已有安全任务正在执行，请等待完成或先取消".into()));
        }
        self.op_seq = self.op_seq.wrapping_add(1);
        let id = self.op_seq;
        let cancel = Arc::new(AtomicBool::new(false));
        self.op_cancel = Some(cancel.clone());
        self.op_active = Some((id, ActiveOp::Scan(label.clone())));
        let done = ctx.completion();
        match thread::Builder::new()
            .name("md-def-scan".into())
            .spawn(move || {
                let (outcome, is_warn) = match defender::start_scan(&kind, &cancel) {
                    ScanOutcome::Clean { elapsed_ms } => (
                        Ok(format!("{label}完成（{:.1} 秒）：未发现威胁", elapsed_ms as f64 / 1000.0)),
                        false,
                    ),
                    ScanOutcome::ThreatsFound { elapsed_ms, summary } => (
                        Ok(format!(
                            "{label}发现威胁（{:.1} 秒）：{summary}",
                            elapsed_ms as f64 / 1000.0
                        )),
                        true,
                    ),
                    ScanOutcome::Cancelled { .. } => (Ok(format!("已取消{label}")), false),
                    ScanOutcome::Unavailable(m) | ScanOutcome::Failed(m) => (Err(m), true),
                };
                let _ = done.complete(MainMsg::Security(SecurityMsg::OpDone {
                    id,
                    label,
                    outcome,
                    is_warn,
                }));
            }) {
            Ok(h) => {
                self.op_worker = Some(h);
                (None, None)
            }
            Err(_) => {
                self.op_active = None;
                self.op_cancel = None;
                (Some("无法启动 Defender 扫描线程".into()), None)
            }
        }
    }

    fn start_sig_update(&mut self, ctx: &ComponentContext<MainWindow>) -> (Option<String>, Option<String>) {
        if self.op_active.is_some() {
            return (None, Some("已有安全任务正在执行，请等待完成或先取消".into()));
        }
        self.op_seq = self.op_seq.wrapping_add(1);
        let id = self.op_seq;
        let cancel = Arc::new(AtomicBool::new(false));
        self.op_cancel = Some(cancel.clone());
        self.op_active = Some((id, ActiveOp::UpdateSigs));
        let done = ctx.completion();
        match thread::Builder::new()
            .name("md-def-update".into())
            .spawn(move || {
                let res = defender::update_signatures(&cancel);
                let is_warn = res.is_err();
                let _ = done.complete(MainMsg::Security(SecurityMsg::OpDone {
                    id,
                    label: "病毒库更新".into(),
                    outcome: res,
                    is_warn,
                }));
            }) {
            Ok(h) => {
                self.op_worker = Some(h);
                (None, None)
            }
            Err(_) => {
                self.op_active = None;
                self.op_cancel = None;
                (Some("无法启动病毒库更新线程".into()), None)
            }
        }
    }

    fn run_write(
        &mut self,
        ctx: &ComponentContext<MainWindow>,
        f: impl FnOnce() -> Result<String, String> + Send + 'static,
    ) -> (Option<String>, Option<String>) {
        if self.write_busy {
            return (None, Some("正在应用上一项修改，请稍候".into()));
        }
        self.write_busy = true;
        let done = ctx.completion();
        if thread::Builder::new()
            .name("md-sec-write".into())
            .spawn(move || {
                let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
                    .unwrap_or_else(|_| Err("安全设置线程异常退出".into()));
                let _ = done.complete(MainMsg::Security(SecurityMsg::WriteDone { ok }));
            })
            .is_err()
        {
            self.write_busy = false;
            return (Some("无法启动安全设置线程".into()), None);
        }
        (None, None)
    }

    pub fn update(
        &mut self,
        msg: SecurityMsg,
        is_security_page: bool,
        ctx: &ComponentContext<MainWindow>,
    ) -> (Option<String>, Option<String>) {
        match msg {
            SecurityMsg::SelectTab(tab) => {
                self.tab = tab;
                if tab == SecurityTab::History && self.history.is_none() {
                    self.start_history(ctx);
                }
            }
            SecurityMsg::RefreshAll | SecurityMsg::RefreshHealth => {
                if is_security_page {
                    self.start_bundle(ctx);
                    self.start_summary(ctx);
                    if self.tab == SecurityTab::History {
                        self.start_history(ctx);
                    }
                }
            }
            SecurityMsg::RefreshSummary => {
                if is_security_page {
                    self.start_summary(ctx);
                }
            }
            SecurityMsg::EnsureSummary => {
                self.summary_debounce.take();
                if is_security_page {
                    self.ensure_summary(ctx);
                }
            }
            SecurityMsg::RefreshHistory => {
                if is_security_page {
                    self.start_history(ctx);
                }
            }
            SecurityMsg::HistoryDone { id, result } => {
                if self.history_seq == id {
                    self.history_loading = false;
                    if let Ok(h) = result {
                        self.history = Some(h);
                    }
                }
            }
            SecurityMsg::WscDone { id, providers, products } => {
                if self.wsc_seq == id {
                    self.wsc_fast = Some((providers, products));
                }
            }
            SecurityMsg::BundleDone { id, result } => {
                let finish = self
                    .bundle
                    .finish(id, Instant::now(), SystemTime::now(), result);
                if finish != Finish::Ignored {
                    self.bundle_timer.take();
                }
                if finish == Finish::RetryDirty && is_security_page && win32::is_app_foreground() {
                    self.start_bundle(ctx);
                }
            }
            SecurityMsg::SummaryDone { id, result } => {
                let finish = self
                    .summary
                    .finish(id, Instant::now(), SystemTime::now(), result);
                if finish != Finish::Ignored {
                    self.summary_timer.take();
                }
                if finish == Finish::RetryDirty && is_security_page {
                    self.start_summary(ctx);
                }
            }
            SecurityMsg::BundleTimeout(id) => {
                if self.bundle.timeout(id, Instant::now(), QueryError::Timeout) {
                    self.bundle_timer.take();
                }
            }
            SecurityMsg::SummaryTimeout(id) => {
                if self
                    .summary
                    .timeout(id, Instant::now(), SummaryError::Timeout)
                {
                    self.summary_timer.take();
                }
            }
            SecurityMsg::OpenUri(uri) => {
                if let Err(e) = security::open_security_page(uri) {
                    return (Some(format!("无法打开 Windows 安全中心：{e}")), None);
                }
                self.bundle.invalidate();
                self.was_foreground = false;
            }
            SecurityMsg::StartQuickScan => {
                return self.start_scan(ScanKind::Quick, "快速扫描".into(), ctx);
            }
            SecurityMsg::StartFullScan => {
                return self.start_scan(ScanKind::Full, "全盘扫描".into(), ctx);
            }
            SecurityMsg::PickCustomScan { folder } => match pick_path(folder, if folder { "选择要扫描的文件夹" } else { "选择要扫描的文件" }) {
                Ok(Some(path)) => {
                    let label = format!(
                        "扫描 {}",
                        path.file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| path.to_string_lossy().to_string())
                    );
                    return self.start_scan(ScanKind::CustomPath(path), label, ctx);
                }
                Ok(None) => {}
                Err(()) => return (Some("无法打开文件或文件夹选择器".into()), None),
            },
            SecurityMsg::StartSigUpdate => {
                return self.start_sig_update(ctx);
            }
            SecurityMsg::CancelOp => {
                if let Some(c) = &self.op_cancel {
                    c.store(true, Ordering::Release);
                }
                return (None, Some("正在取消当前任务…".into()));
            }
            SecurityMsg::OpDone {
                id,
                label: _,
                outcome,
                is_warn,
            } => {
                if self.op_active.as_ref().is_some_and(|(cur, _)| *cur == id) {
                    self.op_active = None;
                    self.op_cancel = None;
                    self.op_worker.take();
                }
                self.bundle.invalidate();
                self.start_bundle(ctx);
                if self.tab == SecurityTab::History || is_warn {
                    self.start_history(ctx);
                }
                return match outcome {
                    Ok(msg) => {
                        if is_warn {
                            (Some(msg), None)
                        } else {
                            (None, Some(msg))
                        }
                    }
                    Err(e) => (Some(e), None),
                };
            }
            SecurityMsg::SetMapsIdx(Some(idx)) => {
                if idx < MAPS_OPTIONS.len() {
                    let label = MAPS_OPTIONS[idx];
                    let patch = PreferencePatch {
                        maps_reporting: Some(idx as u32),
                        ..Default::default()
                    };
                    return self.run_write(ctx, move || {
                        defender::set_preference_patch(&patch)?;
                        Ok(format!("云端保护已设为：{label}"))
                    });
                }
            }
            SecurityMsg::SetSampleIdx(Some(idx)) => {
                if idx < SAMPLE_OPTIONS.len() {
                    let label = SAMPLE_OPTIONS[idx];
                    let patch = PreferencePatch {
                        submit_samples: Some(idx as u32),
                        ..Default::default()
                    };
                    return self.run_write(ctx, move || {
                        defender::set_preference_patch(&patch)?;
                        Ok(format!("样本提交已设为：{label}"))
                    });
                }
            }
            SecurityMsg::SetPuaIdx(Some(idx)) => {
                if idx < PUA_OPTIONS.len() {
                    let label = PUA_OPTIONS[idx];
                    let patch = PreferencePatch {
                        pua_protection: Some(idx as u32),
                        ..Default::default()
                    };
                    return self.run_write(ctx, move || {
                        defender::set_preference_patch(&patch)?;
                        Ok(format!("PUA 防护已设为：{label}"))
                    });
                }
            }
            SecurityMsg::PatchPref(patch, label) => {
                return self.run_write(ctx, move || {
                    defender::set_preference_patch(&patch)?;
                    Ok(format!("已更新：{label}"))
                });
            }
            SecurityMsg::ToggleFirewall { profile, enabled } => {
                let pname = match profile {
                    FirewallProfile::Domain => "域防火墙",
                    FirewallProfile::Private => "专用网络防火墙",
                    FirewallProfile::Public => "公用网络防火墙",
                };
                return self.run_write(ctx, move || {
                    firewall::set_profile_enabled(profile, enabled)?;
                    Ok(format!(
                        "{pname}已{}",
                        if enabled { "开启" } else { "关闭" }
                    ))
                });
            }
            SecurityMsg::WriteDone { ok } => {
                self.write_busy = false;
                self.bundle.invalidate();
                self.start_bundle(ctx);
                if self.tab == SecurityTab::History {
                    self.start_history(ctx);
                }
                return match ok {
                    Ok(msg) => (None, Some(msg)),
                    Err(err) => (Some(err), None),
                };
            }
            SecurityMsg::SetExclKind(Some(idx)) => {
                self.excl_kind = idx.min(2);
            }
            SecurityMsg::EditExclDraft(val) => {
                self.excl_draft = val;
            }
            SecurityMsg::PickExclFolder => match pick_path(true, "选择要排除的文件夹") {
                Ok(Some(p)) => {
                    self.excl_kind = 0;
                    self.excl_draft = p.to_string_lossy().to_string();
                }
                Ok(None) => {}
                Err(()) => return (Some("无法打开文件夹选择器".into()), None),
            },
            SecurityMsg::RequestAddExclusion => {
                let kind = excl_kind_from_idx(self.excl_kind);
                match defender::validate_exclusion(kind, &self.excl_draft) {
                    Ok(value) => {
                        self.confirm_seq = self.confirm_seq.wrapping_add(1);
                        self.confirm = Some((
                            self.confirm_seq,
                            ConfirmAction::AddExclusion { kind, value },
                        ));
                    }
                    Err(e) => return (Some(e), None),
                }
            }
            SecurityMsg::RemoveExclusion { kind, value } => {
                return self.run_write(ctx, move || {
                    defender::remove_exclusion(kind, &value)?;
                    Ok(format!("已移除排除项：{value}"))
                });
            }
            SecurityMsg::RequestRestore(name) => {
                self.confirm_seq = self.confirm_seq.wrapping_add(1);
                self.confirm = Some((self.confirm_seq, ConfirmAction::RestoreQuarantine(name)));
            }
            SecurityMsg::RequestDisableRealtime => {
                self.confirm_seq = self.confirm_seq.wrapping_add(1);
                self.confirm = Some((self.confirm_seq, ConfirmAction::DisableRealtime));
            }
            SecurityMsg::ConfirmClosed(id, answer) => {
                let Some((cur, action)) = self.confirm.take() else {
                    return (None, None);
                };
                if cur != id || !is_security_page || answer != ContentDialogResult::Primary {
                    return (None, None);
                }
                match action {
                    ConfirmAction::RestoreQuarantine(name) => {
                        return self.run_write(ctx, move || defender::restore_quarantine_item(&name));
                    }
                    ConfirmAction::AddExclusion { kind, value } => {
                        self.excl_draft.clear();
                        return self.run_write(ctx, move || {
                            defender::add_exclusion(kind, &value)?;
                            Ok(format!("已添加排除项：{value}"))
                        });
                    }
                    ConfirmAction::DisableRealtime => {
                        let patch = PreferencePatch {
                            disable_realtime: Some(true),
                            ..Default::default()
                        };
                        return self.run_write(ctx, move || {
                            defender::set_preference_patch(&patch)?;
                            Ok("实时保护已关闭（请留意系统风险）".into())
                        });
                    }
                }
            }
            SecurityMsg::ToggleDriverScan(on) => {
                self.auto_scan_downloads.store(on, Ordering::Release);
            }
            SecurityMsg::SetMapsIdx(None)
            | SecurityMsg::SetSampleIdx(None)
            | SecurityMsg::SetPuaIdx(None)
            | SecurityMsg::SetExclKind(None) => {}
        }
        (None, None)
    }

    fn av_summary(&self) -> security::AvSummary {
        let bundle = self.bundle.last_success.as_ref().map(|s| &s.value);
        let defender_passive = bundle.and_then(|b| {
            b.defender.status.running_mode.map(|m| {
                matches!(m, DefenderRunningMode::Passive | DefenderRunningMode::SxsPassive)
            })
        });
        if let Some(b) = bundle {
            let overall = b
                .providers
                .as_ref()
                .map_err(|e| *e)
                .and_then(|p| p.antivirus.ok_or(QueryError::Other));
            return security::summarize_av_status(overall, &b.products.antivirus, defender_passive);
        }
        if let Some((providers, products)) = &self.wsc_fast {
            let overall = providers
                .as_ref()
                .map_err(|e| *e)
                .and_then(|p| p.antivirus.ok_or(QueryError::Other));
            return security::summarize_av_status(overall, &products.antivirus, None);
        }
        if self.bundle.error.is_some() {
            return security::summarize_av_status(Err(QueryError::Other), &[], None);
        }
        security::AvSummary {
            title: "正在读取 Windows 安全中心状态…".into(),
            detail: None,
            tone: security::AvSummaryTone::Unknown,
        }
    }

    pub(super) fn home_summary(&self) -> String {
        if self.bundle.last_success.is_none() && self.wsc_fast.is_none() && self.bundle.error.is_none() {
            return t("View antivirus status");
        }
        self.av_summary().title
    }

    pub(super) fn confirm_dialog(&self, ctx: &mut ViewContext<MainWindow>) -> Option<ContentDialog> {
        let (id, action) = self.confirm.as_ref()?;
        let id = *id;
        let (title, primary, body) = match action {
            ConfirmAction::RestoreQuarantine(name) => (
                "确认还原隔离项",
                "还原文件",
                format!("将从 Windows Defender 隔离区还原：\n\n{name}\n\n还原后该文件可能重新运行，请确认来源可信。"),
            ),
            ConfirmAction::AddExclusion { kind, value } => (
                "确认添加 Defender 排除项",
                "确认添加",
                format!(
                    "类型：{}\n内容：{}\n\n排除项会跳过 Windows Defender 扫描，仅建议用于可信的游戏或开发构建目录。",
                    excl_kind_label(*kind),
                    path_display(Path::new(value))
                ),
            ),
            ConfirmAction::DisableRealtime => (
                "确认关闭实时保护",
                "关闭实时保护",
                "关闭后新下载或执行的文件将不会被 Defender 实时拦截。若系统启用了篡改防护，Windows 可能会拒绝此操作。".into(),
            ),
        };
        Some(
            ContentDialog::new()
                .is_open(true)
                .title(title)
                .primary_button_text(primary)
                .close_button_text("取消")
                .default_button(ContentDialogButton::Close)
                .content(
                    TextBlock::new()
                        .text(body)
                        .text_wrapping(TextWrapping::Wrap),
                )
                .on_closed(ctx.callback(move |ans: ContentDialogResult| {
                    MainMsg::Security(SecurityMsg::ConfirmClosed(id, ans))
                })),
        )
    }

    pub(super) fn render(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> Vec<View> {
        let summary = self.av_summary();
        let (glyph, color) = match summary.tone {
            security::AvSummaryTone::Healthy => ("\u{EA18}", c.success),
            security::AvSummaryTone::Warning => ("\u{E7BA}", c.warning),
            security::AvSummaryTone::Unknown => ("\u{E9CE}", c.secondary),
        };
        let mut text_children: Vec<View> = vec![TextBlock::new()
            .text(summary.title)
            .font_size(16.0)
            .font_weight(FontWeight::SEMI_BOLD)
            .text_wrapping(TextWrapping::Wrap)
            .into()];
        if let Some(detail) = summary.detail {
            text_children.push(
                TextBlock::new()
                    .text(detail)
                    .font_size(12.5)
                    .foreground(c.secondary)
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
        } else if let Some(s) = self.bundle.last_success.as_ref() {
            let at: DateTime<Local> = s.wall.into();
            text_children.push(
                TextBlock::new()
                    .text(format!("已于 {} 确认", at.format("%H:%M")))
                    .font_size(12.0)
                    .foreground(c.secondary)
                    .into(),
            );
        }
        let hero = Border::new()
            .background(Brush::Theme(ThemeBrush::CardBackground))
            .border_brush(Brush::Theme(ThemeBrush::CardStroke))
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(8.0)
            .padding(Thickness::uniform(16.0))
            .content(
                Grid::new()
                    .columns([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
                    .column_spacing(14.0)
                    .children((
                        FontIcon::new()
                            .glyph(glyph)
                            .font_size(28.0)
                            .foreground(color)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0),
                        StackPanel::new()
                            .spacing(3.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1)
                            .children(text_children),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(8.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(2)
                            .children((
                                hand_btn_wide(
                                    "打开 Windows 安全中心",
                                    true,
                                    true,
                                    160.0,
                                    ctx.message(MainMsg::Security(SecurityMsg::OpenUri(
                                        security::WINDOWS_SECURITY_URI,
                                    ))),
                                ),
                                hand_btn_wide(
                                    "刷新",
                                    false,
                                    !self.bundle.is_running(),
                                    58.0,
                                    ctx.message(MainMsg::Security(SecurityMsg::RefreshAll)),
                                ),
                            )),
                    )),
            );

        let system_links = grouped_card_with_dividers(
            vec![
                action_line(
                    "扫描、隔离、排除项与防火墙",
                    "由 Windows 安全中心统一管理，MagicDeck 不修改任何杀毒服务或配置。",
                    hand_wrap(
                        Button::new()
                            .min_width(110.0)
                            .height(32.0)
                            .content("病毒和威胁防护")
                            .on_click(ctx.message(MainMsg::Security(SecurityMsg::OpenUri(
                                security::URI_THREAT,
                            )))),
                    )
                    .into(),
                    c,
                ),
                action_line(
                    "防火墙和网络保护",
                    "在系统设置中查看或调整域、专用与公用网络防火墙。",
                    hand_wrap(
                        Button::new()
                            .min_width(110.0)
                            .height(32.0)
                            .content("打开防火墙")
                            .on_click(ctx.message(MainMsg::Security(SecurityMsg::OpenUri(
                                security::URI_NETWORK,
                            )))),
                    )
                    .into(),
                    c,
                ),
                action_line(
                    "保护历史记录与排除项",
                    "打开 Windows 安全中心查看检测历史、隔离文件和排除路径。",
                    hand_wrap(
                        Button::new()
                            .min_width(110.0)
                            .height(32.0)
                            .content("打开历史记录")
                            .on_click(ctx.message(MainMsg::Security(SecurityMsg::OpenUri(
                                security::URI_HISTORY,
                            )))),
                    )
                    .into(),
                    c,
                ),
                action_line(
                    "弹窗拦截",
                    &popup_summary_line(&self.summary, popup_blocker::now_unix_secs()),
                    hand_wrap(
                        Button::new()
                            .element_ref(&self.rule_focus_ref)
                            .min_width(110.0)
                            .height(32.0)
                            .content("管理规则与记录")
                            .on_click(ctx.message(MainMsg::Navigate(Some("popup_blocker".into())))),
                    )
                    .into(),
                    c,
                ),
            ],
            c,
        );

        vec![
            hero.into(),
            section_title("系统安全入口"),
            system_links,
        ]
    }

    fn render_hero(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> View {
        let bundle = self.bundle.last_success.as_ref().map(|s| &s.value);
        let av_health = bundle.and_then(|b| b.providers.as_ref().ok()?.antivirus);
        let primary_product = bundle.and_then(|b| b.products.antivirus.first());
        let primary_name = primary_product
            .map(|p| p.display_name.clone())
            .unwrap_or_else(|| "Windows Defender".into());
        let third_party_active =
            primary_product.is_some_and(|p| p.enabled && !p.is_windows_defender());
        let (title, glyph, color) = if self.bundle.waiting() && bundle.is_none() {
            ("正在读取 Windows 安全中心状态…".into(), "\u{E9F5}", c.secondary)
        } else {
            match av_health {
                Some(AvHealth::Good) => (format!("{primary_name} · 正在保护"), "\u{EA18}", c.success),
                Some(AvHealth::Poor) => (format!("{primary_name} · 需要处理"), "\u{E7BA}", c.warning),
                Some(AvHealth::Snoozed) => (format!("{primary_name} · 保护已暂停"), "\u{E769}", c.warning),
                Some(AvHealth::NotMonitored) => ("Windows 未监视防病毒状态".into(), "\u{E9CE}", c.secondary),
                None if self.bundle.error.is_some() => ("暂时无法确认安全中心状态".into(), "\u{E9CE}", c.secondary),
                None => ("Windows 安全中心".into(), "\u{EA18}", c.secondary),
            }
        };

        let mut meta_parts: Vec<String> = Vec::new();
        if let Some(s) = self.bundle.last_success.as_ref() {
            let at: DateTime<Local> = s.wall.into();
            meta_parts.push(format!("已于 {} 检查", at.format("%H:%M")));
        }
        if let Some(b) = bundle {
            if third_party_active {
                let dmode = match b.defender.status.running_mode {
                    Some(DefenderRunningMode::Passive) | Some(DefenderRunningMode::SxsPassive) => {
                        "Windows Defender 被动模式"
                    }
                    Some(DefenderRunningMode::Disabled) => "Windows Defender 已停用",
                    _ => "Windows Defender 未作为主引擎",
                };
                meta_parts.push(dmode.into());
            }
            if let Some(ver) = &b.defender.status.sig_version {
                let prefix = if third_party_active {
                    "Defender 病毒库"
                } else {
                    "病毒库"
                };
                meta_parts.push(format!("{prefix} {ver}"));
            }
            if !third_party_active {
                if let Some(ts) = b.defender.status.sig_updated_unix {
                    meta_parts.push(format!("更新于 {}", fmt_unix(ts)));
                }
                match b.defender.status.quick_scan_age_days {
                    Some(0) => meta_parts.push("今日已快速扫描".into()),
                    Some(d) => meta_parts.push(format!("上次快扫 {d} 天前")),
                    None => {}
                }
            }
        }
        let meta = if meta_parts.is_empty() {
            "直接接管 Windows 安全中心与 Defender，不内置额外病毒库。".into()
        } else {
            meta_parts.join(" · ")
        };

        let busy_op = self.op_active.is_some();
        let right_actions = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(8.0)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(2)
            .children((
                hand_btn_wide(
                    "快速扫描",
                    true,
                    !busy_op,
                    84.0,
                    ctx.message(MainMsg::Security(SecurityMsg::StartQuickScan)),
                ),
                hand_btn_wide(
                    "更新定义",
                    false,
                    !busy_op,
                    80.0,
                    ctx.message(MainMsg::Security(SecurityMsg::StartSigUpdate)),
                ),
                hand_btn_wide(
                    "刷新",
                    false,
                    !self.bundle.is_running(),
                    58.0,
                    ctx.message(MainMsg::Security(SecurityMsg::RefreshAll)),
                ),
                hand_btn_wide(
                    "系统页",
                    false,
                    true,
                    68.0,
                    ctx.message(MainMsg::Security(SecurityMsg::OpenUri(
                        security::WINDOWS_SECURITY_URI,
                    ))),
                ),
            ));

        let header = Grid::new()
            .columns([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
            .column_spacing(14.0)
            .children((
                FontIcon::new()
                    .glyph(glyph)
                    .font_size(28.0)
                    .foreground(color)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0),
                StackPanel::new()
                    .spacing(3.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(1)
                    .children((
                        TextBlock::new()
                            .text(title)
                            .font_size(16.0)
                            .font_weight(FontWeight::SEMI_BOLD)
                            .text_wrapping(TextWrapping::Wrap),
                        TextBlock::new()
                            .text(meta)
                            .font_size(12.0)
                            .foreground(c.secondary)
                            .text_wrapping(TextWrapping::Wrap),
                    )),
                right_actions,
            ));

        let mut rows: Vec<View> = vec![header.into()];
        if let Some((_, op)) = &self.op_active {
            let label = match op {
                ActiveOp::Scan(name) => format!("Defender 正在执行{name}…"),
                ActiveOp::UpdateSigs => "Defender 正在更新病毒库…".into(),
            };
            rows.push(
                Grid::new()
                    .margin(Thickness::new(0.0, 12.0, 0.0, 0.0))
                    .columns([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
                    .column_spacing(12.0)
                    .children((
                        TextBlock::new()
                            .text(label)
                            .font_size(12.5)
                            .foreground(c.secondary)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0),
                        ProgressBar::new()
                            .is_indeterminate(true)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1),
                        Border::new()
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(2)
                            .content(compact_btn(
                                "取消",
                                false,
                                true,
                                ctx.message(MainMsg::Security(SecurityMsg::CancelOp)),
                            )),
                    ))
                    .into(),
            );
        }

        grouped_card(vec![Border::new()
            .padding(Thickness::uniform(18.0))
            .content(StackPanel::new().children(rows))
            .into()])
    }

    fn render_tabs(&self, ctx: &mut ViewContext<MainWindow>) -> View {
        let tabs = [
            (SecurityTab::Overview, "防护概览"),
            (SecurityTab::History, "历史与隔离"),
            (SecurityTab::Settings, "排除与设置"),
        ];
        let btns: Vec<View> = tabs
            .into_iter()
            .map(|(tab, label)| {
                let active = self.tab == tab;
                hand_wrap(
                    Button::new()
                        .style(if active {
                            ButtonStyle::Accent
                        } else {
                            ButtonStyle::Subtle
                        })
                        .min_width(96.0)
                        .height(32.0)
                        .content(label.to_string())
                        .on_click(ctx.message(MainMsg::Security(SecurityMsg::SelectTab(tab)))),
                )
                .into()
            })
            .collect();
        Border::new()
            .horizontal_alignment(HorizontalAlignment::Left)
            .background(Brush::Theme(ThemeBrush::CardBackground))
            .border_brush(Brush::Theme(ThemeBrush::CardStroke))
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(8.0)
            .padding(Thickness::uniform(4.0))
            .content(
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(4.0)
                    .children(btns),
            )
            .into()
    }

    fn render_overview(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> Vec<View> {
        let b = self.bundle.last_success.as_ref().map(|s| &s.value);
        let st = b.map(|v| &v.defender.status);
        let primary_product = b.and_then(|v| v.products.antivirus.first());
        let third_party_active =
            primary_product.is_some_and(|p| p.enabled && !p.is_windows_defender());

        let (av_title_val, av_sub, av_color) = if let (true, Some(p)) =
            (third_party_active, primary_product)
        {
            let dmode = match st.and_then(|s| s.running_mode) {
                Some(DefenderRunningMode::Passive) | Some(DefenderRunningMode::SxsPassive) => {
                    "Defender 处于被动模式"
                }
                Some(DefenderRunningMode::Disabled) => "Defender 已停用",
                _ => "Defender 未接管实时保护",
            };
            let defs = if p.defs_up_to_date {
                "病毒库最新"
            } else {
                "病毒库需更新"
            };
            (
                format!("{} 正在保护", p.display_name),
                format!("第三方防病毒已接管 · {defs} · {dmode}"),
                if p.defs_up_to_date { c.success } else { c.warning },
            )
        } else if let Some(st) = st {
            let mode = match st.running_mode {
                Some(DefenderRunningMode::Normal) => "正常模式",
                Some(DefenderRunningMode::Passive) | Some(DefenderRunningMode::SxsPassive) => "被动模式",
                Some(DefenderRunningMode::Disabled) => "已停用",
                _ => "未知",
            };
            let rt = bool_badge(st.realtime_enabled, "实时开", "实时关");
            let bh = bool_badge(st.behavior_enabled, "行为开", "行为关");
            let tp = bool_badge(st.is_tamper_protected, "防篡改开", "防篡改关");
            let val = if st.realtime_enabled == Some(true) {
                "实时保护已开启"
            } else if st.realtime_enabled == Some(false) {
                "实时保护未开启"
            } else {
                "系统状态"
            };
            let color = match st.realtime_enabled {
                Some(true) => c.success,
                Some(false) => c.warning,
                None => c.secondary,
            };
            (val.to_string(), format!("{mode} · {rt} · {bh} · {tp}"), color)
        } else {
            ("系统状态".into(), "等待读取 Defender 状态…".into(), c.secondary)
        };

        let sig_sub = if let Some(st) = st {
            let q = st
                .quick_scan_age_days
                .map(|d| format!("{d} 天前"))
                .unwrap_or_else(|| "暂无记录".into());
            let f = st
                .full_scan_age_days
                .map(|d| format!("{d} 天前"))
                .unwrap_or_else(|| "从未执行".into());
            format!(
                "版本 {} · 快扫 {q} · 全盘 {f}",
                st.sig_version.as_deref().unwrap_or("—")
            )
        } else {
            "未获取病毒库与扫描记录".into()
        };

        let fw = b.map(|v| &v.firewall);
        let (fw_val, fw_sub, fw_color) = if let Some(fw) = fw {
            if fw.any_known() {
                let n = fw.enabled_count();
                let d = bool_badge(fw.domain, "域 开", "域 关");
                let p = bool_badge(fw.private, "专用 开", "专用 关");
                let pub_ = bool_badge(fw.public, "公用 开", "公用 关");
                (
                    format!("{n}/3 配置文件已启用"),
                    format!("{d} · {p} · {pub_}"),
                    if fw.all_on() { c.success } else { c.warning },
                )
            } else {
                ("状态不可用".into(), "点击管理防火墙设置".into(), c.secondary)
            }
        } else {
            ("读取中…".into(), "域 / 专用 / 公用".into(), c.secondary)
        };

        let sig_val = st
            .and_then(|s| s.sig_updated_unix)
            .map(fmt_unix)
            .unwrap_or_else(|| "—".into());
        let popup_text = popup_summary_line(&self.summary, popup_blocker::now_unix_secs());
        let grid_row_1 = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Star(1.0)])
            .column_spacing(12.0)
            .children((
                status_tile(
                    "\u{EA18}",
                    av_color,
                    "病毒与威胁防护",
                    &av_title_val,
                    &av_sub,
                    "打开",
                    None,
                    ctx.message(MainMsg::Security(SecurityMsg::OpenUri(
                        security::URI_THREAT,
                    ))),
                    c,
                )
                .grid_column(0),
                status_tile(
                    "\u{E72C}",
                    c.accent,
                    if third_party_active {
                        "Defender 病毒库与扫描"
                    } else {
                        "病毒库与扫描"
                    },
                    &sig_val,
                    &sig_sub,
                    "更新",
                    None,
                    ctx.message(MainMsg::Security(SecurityMsg::StartSigUpdate)),
                    c,
                )
                .grid_column(1),
            ));

        let grid_row_2 = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Star(1.0)])
            .column_spacing(12.0)
            .children((
                status_tile(
                    "\u{E968}",
                    fw_color,
                    "Windows 防火墙",
                    &fw_val,
                    &fw_sub,
                    "管理",
                    None,
                    ctx.message(MainMsg::Security(SecurityMsg::SelectTab(
                        SecurityTab::Settings,
                    ))),
                    c,
                )
                .grid_column(0),
                status_tile(
                    "\u{F140}",
                    c.accent,
                    "弹窗拦截",
                    &popup_text,
                    "应用规则、窗口记录与抓窗拦截",
                    "管理规则",
                    Some(&self.rule_focus_ref),
                    ctx.message(MainMsg::Navigate(Some("popup_blocker".into()))),
                    c,
                )
                .grid_column(1),
            ));

        let busy_op = self.op_active.is_some();
        let scan_rows = vec![
            action_line(
                "快速扫描",
                "调用 Defender 扫描常用启动项与系统高风险目录",
                hand_btn_wide(
                    "开始",
                    true,
                    !busy_op,
                    76.0,
                    ctx.message(MainMsg::Security(SecurityMsg::StartQuickScan)),
                ),
                c,
            ),
            action_line(
                "全盘扫描",
                "扫描所有本地磁盘与文件（耗时较长，可随时取消）",
                hand_btn_wide(
                    "开始",
                    false,
                    !busy_op,
                    76.0,
                    ctx.message(MainMsg::Security(SecurityMsg::StartFullScan)),
                ),
                c,
            ),
            action_line(
                "自定义扫描",
                "指定单个文件或文件夹交由 Windows Defender 查杀",
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(8.0)
                    .children((
                        hand_btn_wide(
                            "扫描文件",
                            false,
                            !busy_op,
                            80.0,
                            ctx.message(MainMsg::Security(SecurityMsg::PickCustomScan {
                                folder: false,
                            })),
                        ),
                        hand_btn_wide(
                            "扫描文件夹",
                            false,
                            !busy_op,
                            92.0,
                            ctx.message(MainMsg::Security(SecurityMsg::PickCustomScan {
                                folder: true,
                            })),
                        ),
                    ))
                    .into(),
                c,
            ),
        ];

        vec![
            grid_row_1.into(),
            grid_row_2.into(),
            section_title("Defender 扫描"),
            grouped_card_with_dividers(scan_rows, c),
        ]
    }

    fn render_history(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> Vec<View> {
        let mut q_rows = vec![action_line(
            "Defender 隔离区",
            "通过 MpCmdRun -Restore -ListAll 读取当前隔离项",
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(8.0)
                .children((
                    hand_btn_wide(
                        "刷新",
                        false,
                        !self.history_loading,
                        68.0,
                        ctx.message(MainMsg::Security(SecurityMsg::RefreshHistory)),
                    ),
                    hand_btn_wide(
                        "系统保护历史",
                        false,
                        true,
                        108.0,
                        ctx.message(MainMsg::Security(SecurityMsg::OpenUri(
                            security::URI_HISTORY,
                        ))),
                    ),
                ))
                .into(),
            c,
        )];

        if self.history_loading && self.history.is_none() {
            q_rows.push(plain_note("正在读取隔离区与威胁记录…", c));
        } else if let Some(h) = &self.history {
            match &h.quarantine {
                Ok(items) if items.is_empty() => q_rows.push(plain_note("当前隔离区为空。", c)),
                Ok(items) => {
                    for item in items {
                        let detail = if item.details.is_empty() {
                            "隔离文件详情不可用".into()
                        } else {
                            item.details
                                .iter()
                                .map(|d| path_display(Path::new(d)))
                                .collect::<Vec<_>>()
                                .join(" · ")
                        };
                        q_rows.push(action_line(
                            &item.threat_name,
                            &detail,
                            compact_btn(
                                "还原",
                                false,
                                !self.write_busy,
                                ctx.message(MainMsg::Security(SecurityMsg::RequestRestore(
                                    item.threat_name.clone(),
                                ))),
                            ),
                            c,
                        ));
                    }
                }
                Err(e) => q_rows.push(plain_note(&format!("无法读取隔离区：{e}"), c)),
            }
        }

        let mut t_rows: Vec<View> = Vec::new();
        if let Some(h) = &self.history {
            match &h.threats {
                Ok(list) if list.is_empty() => {
                    t_rows.push(plain_note("未查询到 Defender 威胁检测记录。", c))
                }
                Ok(list) => {
                    for t_item in list {
                        let state = if t_item.is_active {
                            "活跃威胁"
                        } else if t_item.action_success == Some(true) {
                            "已处理"
                        } else {
                            "历史记录"
                        };
                        let when = t_item
                            .detected_unix
                            .map(fmt_unix)
                            .unwrap_or_else(|| "时间未知".into());
                        let res_s = if t_item.resources.is_empty() {
                            "无文件路径详情".into()
                        } else {
                            t_item
                                .resources
                                .iter()
                                .take(2)
                                .map(|r| path_display(Path::new(r)))
                                .collect::<Vec<_>>()
                                .join("；")
                        };
                        t_rows.push(
                            StackPanel::new()
                                .margin(Thickness::new(18.0, 10.0, 18.0, 10.0))
                                .spacing(3.0)
                                .children((
                                    TextBlock::new()
                                        .text(format!(
                                            "{} · {state} · 严重级 {}",
                                            t_item.threat_name, t_item.severity_id
                                        ))
                                        .font_size(13.5)
                                        .font_weight(FontWeight::SEMI_BOLD)
                                        .text_wrapping(TextWrapping::Wrap),
                                    TextBlock::new()
                                        .text(format!("{when} · {res_s}"))
                                        .font_size(12.0)
                                        .foreground(c.secondary)
                                        .text_wrapping(TextWrapping::Wrap),
                                ))
                                .into(),
                        );
                    }
                }
                Err(e) => t_rows.push(plain_note(&format!("无法读取检测历史：{e}"), c)),
            }
        } else if !self.history_loading {
            t_rows.push(plain_note("点击右上角刷新读取检测历史。", c));
        } else {
            t_rows.push(plain_note("正在加载…", c));
        }

        vec![
            section_title("隔离区"),
            grouped_card_with_dividers(q_rows, c),
            section_title("威胁检测历史"),
            grouped_card_with_dividers(t_rows, c),
        ]
    }

    fn render_settings(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> Vec<View> {
        let b = self.bundle.last_success.as_ref().map(|s| &s.value);
        let prefs = b.map(|v| &v.defender.prefs);
        let st = b.map(|v| &v.defender.status);
        let tamper_on = st.and_then(|s| s.is_tamper_protected) == Some(true);
        let busy_w = self.write_busy;

        // Exclusions card
        let readable = prefs.map(|p| p.exclusions_readable).unwrap_or(false);
        let mut excl_rows = vec![action_line(
            "添加排除项",
            if readable {
                "将可信的游戏目录、构建缓存或进程加入 Defender 白名单"
            } else {
                "当前进程无权读取排除项列表（需要管理员权限）"
            },
            hand_btn_wide(
                "系统排除项",
                false,
                true,
                96.0,
                ctx.message(MainMsg::Security(SecurityMsg::OpenUri(
                    security::URI_EXCLUSIONS,
                ))),
            ),
            c,
        )];
        excl_rows.push(
            Grid::new()
                .margin(Thickness::new(18.0, 10.0, 18.0, 10.0))
                .columns([
                    GridLength::Auto,
                    GridLength::Star(1.0),
                    GridLength::Auto,
                    GridLength::Auto,
                ])
                .column_spacing(8.0)
                .children((
                    ComboBox::new()
                        .min_width(126.0)
                        .items_source(
                            EXCL_KIND_OPTIONS
                                .iter()
                                .map(|s| s.to_string())
                                .collect::<Vec<_>>(),
                        )
                        .selected_index(Some(self.excl_kind))
                        .on_selection_changed(ctx.callback(|idx| {
                            MainMsg::Security(SecurityMsg::SetExclKind(idx))
                        }))
                        .grid_column(0),
                    TextBox::new()
                        .placeholder_text(match self.excl_kind {
                            0 => "例如 D:\\Games 或 D:\\Desktop\\tmp",
                            1 => "例如 rustc.exe",
                            _ => "例如 .log",
                        })
                        .text(self.excl_draft.clone())
                        .on_text_changed(ctx.callback(|s: Rc<str>| {
                            MainMsg::Security(SecurityMsg::EditExclDraft(s.to_string()))
                        }))
                        .grid_column(1),
                    Border::new()
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(2)
                        .content(hand_btn_wide(
                            "浏览",
                            false,
                            readable && !busy_w,
                            60.0,
                            ctx.message(MainMsg::Security(SecurityMsg::PickExclFolder)),
                        )),
                    Border::new()
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(3)
                        .content(hand_btn_wide(
                            "添加",
                            true,
                            readable && !busy_w && !self.excl_draft.trim().is_empty(),
                            60.0,
                            ctx.message(MainMsg::Security(SecurityMsg::RequestAddExclusion)),
                        )),
                ))
                .into(),
        );
        if let Some(p) = prefs {
            if p.exclusions_readable {
                let mut total = 0usize;
                for (kind, items) in [
                    (ExclusionKind::Path, &p.exclusion_paths),
                    (ExclusionKind::Process, &p.exclusion_processes),
                    (ExclusionKind::Extension, &p.exclusion_extensions),
                ] {
                    for val in items {
                        total += 1;
                        excl_rows.push(action_line(
                            &path_display(Path::new(val)),
                            excl_kind_label(kind),
                            compact_btn(
                                "移除",
                                false,
                                !busy_w,
                                ctx.message(MainMsg::Security(SecurityMsg::RemoveExclusion {
                                    kind,
                                    value: val.clone(),
                                })),
                            ),
                            c,
                        ));
                    }
                }
                if total == 0 {
                    excl_rows.push(plain_note("当前未配置任何 Defender 排除项。", c));
                }
            }
        }

        // Firewall card
        let fw = b.map(|v| &v.firewall).cloned().unwrap_or_default();
        let fw_rows = vec![
            switch_row(
                "域网络防火墙",
                "加入企业域网络时生效",
                fw.domain.unwrap_or(false),
                !busy_w && fw.domain.is_some(),
                ctx.callback(|on| {
                    MainMsg::Security(SecurityMsg::ToggleFirewall {
                        profile: FirewallProfile::Domain,
                        enabled: on,
                    })
                }),
                c,
            ),
            switch_row(
                "专用网络防火墙",
                "家庭或受信任局域网",
                fw.private.unwrap_or(false),
                !busy_w && fw.private.is_some(),
                ctx.callback(|on| {
                    MainMsg::Security(SecurityMsg::ToggleFirewall {
                        profile: FirewallProfile::Private,
                        enabled: on,
                    })
                }),
                c,
            ),
            switch_row(
                "公用网络防火墙",
                "咖啡厅、校园或公共 Wi-Fi",
                fw.public.unwrap_or(false),
                !busy_w && fw.public.is_some(),
                ctx.callback(|on| {
                    MainMsg::Security(SecurityMsg::ToggleFirewall {
                        profile: FirewallProfile::Public,
                        enabled: on,
                    })
                }),
                c,
            ),
        ];

        // Core protection card
        let p = prefs.cloned().unwrap_or_default();
        let mut core_rows: Vec<View> = Vec::new();
        if tamper_on {
            core_rows.push(action_line(
                "篡改防护已开启",
                "实时保护等核心开关受 Windows 锁定；若需临时修改请打开系统安全中心。",
                compact_btn(
                    "前往修改",
                    false,
                    true,
                    ctx.message(MainMsg::Security(SecurityMsg::OpenUri(
                        security::URI_THREAT,
                    ))),
                ),
                c,
            ));
        }
        core_rows.push(switch_row(
            "实时保护",
            "持续监控并拦截恶意文件与行为",
            !p.disable_realtime.unwrap_or(true),
            !busy_w && !tamper_on && p.disable_realtime.is_some(),
            ctx.callback(|on| {
                if on {
                    MainMsg::Security(SecurityMsg::PatchPref(
                        PreferencePatch {
                            disable_realtime: Some(false),
                            ..Default::default()
                        },
                        "实时保护".into(),
                    ))
                } else {
                    MainMsg::Security(SecurityMsg::RequestDisableRealtime)
                }
            }),
            c,
        ));
        core_rows.push(switch_row(
            "行为监控",
            "检测可疑进程注入与异常行为",
            !p.disable_behavior.unwrap_or(false),
            !busy_w && !tamper_on && p.disable_behavior.is_some(),
            ctx.callback(|on: bool| {
                MainMsg::Security(SecurityMsg::PatchPref(
                    PreferencePatch {
                        disable_behavior: Some(!on),
                        ..Default::default()
                    },
                    "行为监控".into(),
                ))
            }),
            c,
        ));
        core_rows.push(switch_row(
            "IOAV 下载与附件保护",
            "扫描通过浏览器或聊天软件下载的文件",
            !p.disable_ioav.unwrap_or(false),
            !busy_w && !tamper_on && p.disable_ioav.is_some(),
            ctx.callback(|on: bool| {
                MainMsg::Security(SecurityMsg::PatchPref(
                    PreferencePatch {
                        disable_ioav: Some(!on),
                        ..Default::default()
                    },
                    "IOAV 下载与附件保护".into(),
                ))
            }),
            c,
        ));
        core_rows.push(combo_row(
            "云端提供保护 (MAPS)",
            "控制 Defender 是否连接云端查杀特征",
            MAPS_OPTIONS.iter().map(|s| s.to_string()).collect(),
            p.maps_reporting.map(|v| (v as usize).min(2)),
            !busy_w && p.maps_reporting.is_some(),
            ctx.callback(|idx| MainMsg::Security(SecurityMsg::SetMapsIdx(idx))),
            c,
        ));
        core_rows.push(combo_row(
            "自动样本提交",
            "遇到未知可疑样本时的处理策略",
            SAMPLE_OPTIONS.iter().map(|s| s.to_string()).collect(),
            p.submit_samples.map(|v| (v as usize).min(3)),
            !busy_w && p.submit_samples.is_some(),
            ctx.callback(|idx| MainMsg::Security(SecurityMsg::SetSampleIdx(idx))),
            c,
        ));
        core_rows.push(combo_row(
            "潜在不需要应用 (PUA)",
            "拦截捆绑广告或流氓软件安装器",
            PUA_OPTIONS.iter().map(|s| s.to_string()).collect(),
            p.pua_protection.map(|v| (v as usize).min(2)),
            !busy_w && p.pua_protection.is_some(),
            ctx.callback(|idx| MainMsg::Security(SecurityMsg::SetPuaIdx(idx))),
            c,
        ));

        // App integration card
        let app_rows = vec![
            switch_row(
                "打开 MagicDeck 驱动前调用 Defender 扫描",
                "仅本次窗口会话有效；下载完成后先经 MpCmdRun 复检再打开",
                self.auto_scan_downloads.load(Ordering::Acquire),
                true,
                ctx.callback(|on| MainMsg::Security(SecurityMsg::ToggleDriverScan(on))),
                c,
            ),
            action_line(
                "弹窗拦截",
                &popup_summary_line(&self.summary, popup_blocker::now_unix_secs()),
                hand_wrap(
                    Button::new()
                        .element_ref(&self.rule_focus_ref)
                        .min_width(96.0)
                        .height(32.0)
                        .content("管理规则与记录")
                        .on_click(ctx.message(MainMsg::Navigate(Some("popup_blocker".into())))),
                )
                .into(),
                c,
            ),
        ];

        vec![
            section_title("排除项管理"),
            grouped_card_with_dividers(excl_rows, c),
            section_title("Windows 防火墙"),
            grouped_card_with_dividers(fw_rows, c),
            section_title("核心防护与云端策略"),
            grouped_card_with_dividers(core_rows, c),
            section_title("应用防护与联动"),
            grouped_card_with_dividers(app_rows, c),
        ]
    }
}

fn status_tile(
    glyph: &str,
    icon_color: Brush,
    title: &str,
    value: &str,
    subtitle: &str,
    btn_label: &str,
    focus_ref: Option<&ElementRef<Button>>,
    on_click: Callback<()>,
    c: UiColors,
) -> Border {
    let mut btn = Button::new()
        .min_width(0.0)
        .height(28.0)
        .padding(Thickness::xy(10.0, 0.0))
        .content(TextBlock::new().text(btn_label.to_string()).font_size(12.0))
        .on_click(on_click);
    if let Some(r) = focus_ref {
        btn = btn.element_ref(r);
    }
    Border::new()
        .background(Brush::Theme(ThemeBrush::CardBackground))
        .border_brush(Brush::Theme(ThemeBrush::CardStroke))
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(8.0)
        .padding(Thickness::uniform(16.0))
        .content(
            StackPanel::new().spacing(6.0).children((
                Grid::new()
                    .columns([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
                    .column_spacing(8.0)
                    .children((
                        FontIcon::new()
                            .glyph(glyph)
                            .font_size(16.0)
                            .foreground(icon_color)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0),
                        TextBlock::new()
                            .text(title.to_string())
                            .font_size(13.0)
                            .foreground(c.secondary)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1),
                        hand_wrap(btn).grid_column(2),
                    )),
                TextBlock::new()
                    .text(value.to_string())
                    .font_size(16.0)
                    .font_weight(FontWeight::SEMI_BOLD)
                    .text_wrapping(TextWrapping::Wrap),
                TextBlock::new()
                    .text(subtitle.to_string())
                    .font_size(12.0)
                    .foreground(c.tertiary)
                    .text_wrapping(TextWrapping::Wrap),
            )),
        )
}

fn action_line(title: &str, sub: &str, trailing: View, c: UiColors) -> View {
    Grid::new()
        .margin(Thickness::new(18.0, 11.0, 18.0, 11.0))
        .columns([GridLength::Star(1.0), GridLength::Auto])
        .column_spacing(12.0)
        .children((
            StackPanel::new()
                .spacing(2.0)
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(0)
                .children((
                    TextBlock::new()
                        .text(title.to_string())
                        .font_size(14.0)
                        .text_wrapping(TextWrapping::Wrap),
                    TextBlock::new()
                        .text(sub.to_string())
                        .font_size(12.0)
                        .foreground(c.secondary)
                        .text_wrapping(TextWrapping::Wrap),
                )),
            Border::new()
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(1)
                .content(trailing),
        ))
        .into()
}

fn switch_row(
    title: &str,
    sub: &str,
    is_on: bool,
    enabled: bool,
    on_toggled: Callback<bool>,
    c: UiColors,
) -> View {
    let toggle = ToggleSwitch::new()
        .is_on(is_on)
        .is_enabled(enabled)
        .on_content("开")
        .off_content("关")
        .min_width(0.0)
        .on_toggled(on_toggled);
    action_line(title, sub, toggle.into(), c)
}

fn combo_row(
    title: &str,
    sub: &str,
    items: Vec<String>,
    selected: Option<usize>,
    enabled: bool,
    on_changed: Callback<Option<usize>>,
    c: UiColors,
) -> View {
    let combo = ComboBox::new()
        .min_width(172.0)
        .is_enabled(enabled)
        .items_source(items)
        .selected_index(selected)
        .on_selection_changed(on_changed);
    action_line(title, sub, combo.into(), c)
}

fn plain_note(msg: &str, c: UiColors) -> View {
    TextBlock::new()
        .text(msg.to_string())
        .margin(Thickness::new(18.0, 12.0, 18.0, 12.0))
        .font_size(13.0)
        .foreground(c.secondary)
        .text_wrapping(TextWrapping::Wrap)
        .into()
}

fn bool_badge<'a>(val: Option<bool>, on_txt: &'a str, off_txt: &'a str) -> &'a str {
    match val {
        Some(true) => on_txt,
        Some(false) => off_txt,
        None => "未知",
    }
}

fn excl_kind_from_idx(idx: usize) -> ExclusionKind {
    match idx {
        0 => ExclusionKind::Path,
        1 => ExclusionKind::Process,
        _ => ExclusionKind::Extension,
    }
}

fn excl_kind_label(kind: ExclusionKind) -> &'static str {
    match kind {
        ExclusionKind::Path => "文件夹 / 文件",
        ExclusionKind::Process => "进程名称",
        ExclusionKind::Extension => "文件扩展名",
    }
}

fn fmt_unix(ts: i64) -> String {
    DateTime::from_timestamp(ts, 0)
        .map(|d| d.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "—".into())
}

fn popup_summary_line(summary: &Query<PopupSummary, SummaryError>, now: i64) -> String {
    if summary.waiting() {
        return t("Checking popup status…");
    }
    match summary.current_success() {
        Some(s) => {
            let v = s.value;
            if !v.configured {
                t("Popup blocker not configured")
            } else if !v.enabled {
                tf("Popup blocker off · {0} rules", &[&v.total_rule_count.to_string()])
            } else if v.is_paused(now) {
                let when = v
                    .pause_until_ts
                    .and_then(|ts| DateTime::from_timestamp(ts, 0))
                    .map(|d| d.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string());
                when.map_or_else(
                    || t("Popup blocker paused"),
                    |time| tf("Popup blocker paused until {0}", &[&time]),
                )
            } else if v.active_rule_count == 0 {
                t("Popup blocker on · No enabled rules")
            } else {
                tf(
                    "Popup blocker on · {0} enabled rules",
                    &[&v.active_rule_count.to_string()],
                )
            }
        }
        None if summary.error.is_some() => t("Popup status unavailable"),
        None => t("View popup settings"),
    }
}

fn path_display(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .flat_map(|ch| {
            if ch.is_control()
                || matches!(
                    ch,
                    '\u{202a}'..='\u{202e}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{200e}'
                        | '\u{200f}'
                        | '\u{061c}'
                )
            {
                ch.escape_unicode().collect::<Vec<_>>()
            } else {
                vec![ch]
            }
        })
        .collect()
}

fn pick_path(folder: bool, title_txt: &str) -> Result<Option<PathBuf>, ()> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, FOS_DONTADDTORECENT, FOS_FILEMUSTEXIST,
        FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
        SIGDN_FILESYSPATH,
    };
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = (|| {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).map_err(|_| ())?;
            let title: Vec<u16> = title_txt.encode_utf16().chain(Some(0)).collect();
            dialog.SetTitle(PCWSTR(title.as_ptr())).map_err(|_| ())?;
            let opts = dialog.GetOptions().map_err(|_| ())?;
            let kind = if folder {
                FOS_PICKFOLDERS
            } else {
                FOS_FILEMUSTEXIST
            };
            dialog
                .SetOptions(
                    opts | kind
                        | FOS_FORCEFILESYSTEM
                        | FOS_PATHMUSTEXIST
                        | FOS_DONTADDTORECENT
                        | FOS_NOCHANGEDIR,
                )
                .map_err(|_| ())?;
            if let Err(e) = dialog.Show(GetActiveWindow()) {
                if e.code().0 as u32 == 0x800704C7 {
                    return Ok(None);
                }
                return Err(());
            }
            let item = dialog.GetResult().map_err(|_| ())?;
            let p = item.GetDisplayName(SIGDN_FILESYSPATH).map_err(|_| ())?;
            if p.is_null() {
                return Err(());
            }
            let path = PathBuf::from(OsString::from_wide(p.as_wide()));
            CoTaskMemFree(Some(p.0 as *const _));
            Ok(Some(path))
        })();
        if hr.is_ok() {
            CoUninitialize();
        }
        result
    }
}
