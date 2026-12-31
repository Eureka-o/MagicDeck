use super::components::{
    grouped_card, grouped_card_with_dividers, hand_btn_wide, hand_wrap, info_row, section_title,
    UiColors,
};
use super::main_window::{MainMsg, MainWindow};
use crate::features::app_profiles::{
    self, ActiveGameStatus, AppProfileRule, CpuPowerSource, CpuTempSource, FpsWarnPolicy,
    GameModeConfig, GameSessionRecord, HudStyle, OptimizationProfile, ProcessHistoryEntry,
    ProcessPolicy, RunningProcessInfo, HUD_FONT_OPTIONS, HUD_REFRESH_OPTIONS,
};
use crate::features::game_tuning::{self, XboxCaptureStatus};
use crate::native::win32;
use crate::state::AppSnapshot;
use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use windows_reactor::*;

const RIGHT_CTRL_W: f64 = 224.0;
const ICON_COL_W: f64 = 22.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GameModeTab {
    #[default]
    General,
    Profiles,
    Appearance,
    Layout,
}

#[derive(Clone)]
pub enum ProfileFieldEdit {
    PerfMode(Option<usize>),
    HunterGear(Option<usize>),
    AcPerfPlan(bool),
    TurboMode(Option<usize>),
    NvMaxPerf(bool),
    AutoHighHz(bool),
    BoostPriority(bool),
    PinGamePCores(bool),
    HighResTimer(bool),
    MemoryTrimTier(Option<usize>),
    AutoStandbyGuard(bool),
    BgThrottleTier(Option<usize>),
    SuppressNotifications(bool),
    ForceEnglishIme(bool),
    KeepAwake(bool),
    LockWinKey(bool),
    XboxOnDemandMode(Option<usize>),
}

#[derive(Clone)]
pub enum GameModeMsg {
    SelectTab(GameModeTab),
    Refresh,
    DataReady {
        history: Vec<ProcessHistoryEntry>,
        sessions: Vec<GameSessionRecord>,
        running: Vec<RunningProcessInfo>,
        live: ActiveGameStatus,
        xbox_status: XboxCaptureStatus,
    },
    XboxQuickWake,
    XboxQuickHibernate(u8),
    XboxActionDone {
        toast: String,
        status: XboxCaptureStatus,
    },
    ToggleEnabled(bool),
    ToggleAutoFullscreen(bool),
    ToggleWaitFullscreen(bool),
    TogglePreview,
    PickExe,
    ExePicked(Option<String>),
    SetDefaultProfile(Option<usize>),
    SelectProfile(Option<usize>),
    EditProfileNameDraft(String),
    SaveProfileName,
    CreateNewProfile,
    DuplicateProfile,
    DeleteSelectedProfile,
    ResetSelectedProfile,
    SetSelectedAsDefaultProfile,
    EditSelectedProfile(ProfileFieldEdit),
    SetGracePeriod(Option<usize>),
    ToggleGlobalEtw(bool),
    ToggleGlobalHud(bool),
    ToggleHudAnchorWindow(bool),
    ToggleKeepHud(bool),
    ToggleLaunchOsd(bool),
    ToggleHotkey(bool),
    ToggleRecordHistory(bool),
    SetHudStyle(Option<usize>),
    SetHudPosition(Option<usize>),
    SetHudOffsetX(i16),
    SetHudOffsetY(i16),
    ResetHudOffset,
    ToggleColoredLabels(bool),
    SetHudRefresh(Option<usize>),
    ToggleReduceMotion(bool),
    SetHudOpacity(u8),
    SetHudFontFamily(Option<usize>),
    SetHudFontSize(u8),
    ToggleTempWarn(bool),
    SetTempWarnC(u32),
    SetTempHotC(u32),
    SetFpsWarnPolicy(Option<usize>),
    SetFpsWarnFps(u32),
    SetFpsCritFps(u32),
    SetCpuTempSource(Option<usize>),
    SetCpuPowerSource(Option<usize>),
    ToggleAdvancedBehavior,
    ToggleSessionsExpanded,
    ToggleSectionExpanded(String),
    ToggleExpandAllSections,
    ToggleRunningExpanded,
    ToggleSection {
        id: String,
        on: bool,
    },
    MoveSection {
        id: String,
        delta: isize,
    },
    ToggleItem {
        section: String,
        item: String,
        on: bool,
    },
    MoveItem {
        section: String,
        item: String,
        delta: isize,
    },
    ResetHudLayout,
    ToggleProcessAllowed {
        exe_name: String,
        title: Option<String>,
        on: bool,
    },
    SetRulePolicy {
        exe: String,
        title: Option<String>,
        idx: Option<usize>,
    },
    SetRuleProfile {
        exe: String,
        idx: Option<usize>,
    },
    ToggleRuleEtw(String),
    RemoveProcess(String),
    QuickAdd {
        exe_name: String,
        title: Option<String>,
        policy: ProcessPolicy,
    },
    ClearHistory,
    ClearSessions,
}

#[derive(Clone, Copy)]
struct CachedUnifiedRowIdx {
    rule_idx: Option<usize>,
    hist_idx: Option<usize>,
}

#[derive(Default)]
struct UnifiedRowsCache {
    valid: bool,
    fingerprint: u64,
    rules_len: usize,
    hist_len: usize,
    rows: Vec<CachedUnifiedRowIdx>,
}

fn compute_unified_fingerprint(rules: &[AppProfileRule], history: &[ProcessHistoryEntry]) -> u64 {
    let mut hasher = DefaultHasher::new();
    rules.len().hash(&mut hasher);
    for rule in rules {
        rule.exe_name.hash(&mut hasher);
        (rule.policy == ProcessPolicy::Ignore).hash(&mut hasher);
    }
    history.len().hash(&mut hasher);
    for entry in history {
        entry.exe_name.hash(&mut hasher);
        entry.last_seen_ms.hash(&mut hasher);
    }
    hasher.finish()
}

#[derive(Default)]
pub struct GameModeState {
    loaded: bool,
    tab: GameModeTab,
    selected_profile_id: String,
    profile_name_draft: String,
    preview_on: bool,
    advanced_behavior_open: bool,
    sessions_expanded: bool,
    expanded_sections: HashSet<String>,
    running_expanded: bool,
    history: Vec<ProcessHistoryEntry>,
    sessions: Vec<GameSessionRecord>,
    running: Vec<RunningProcessInfo>,
    live: ActiveGameStatus,
    xbox_status: XboxCaptureStatus,
    xbox_busy: bool,
    unified_cache: RefCell<UnifiedRowsCache>,
}

const GRACE_CHOICES: &[u32] = &[0, 2, 4, 8, 15];

fn policy_options() -> Vec<String> {
    vec![
        ProcessPolicy::Game.label().into(),
        ProcessPolicy::HudOnly.label().into(),
        ProcessPolicy::PerfOnly.label().into(),
        ProcessPolicy::Ignore.label().into(),
    ]
}

fn gear_options() -> Vec<String> {
    vec![
        "跟随系统默认".into(),
        "1 档 · 静音".into(),
        "2 档 · 凉爽".into(),
        "3 档 · 均衡".into(),
        "4 档 · 激进".into(),
        "5 档 · 满血".into(),
    ]
}

fn memory_trim_tier_options() -> Vec<String> {
    vec![
        "关闭（不清理）".into(),
        "轻量清理（仅后台工作集 · 推荐）".into(),
        "标准清理（工作集 + 系统/注册表缓存 + 低优先级备用）".into(),
        "深度清理（全区域清理 · 含修改页与全部备用列表）".into(),
    ]
}

fn bg_throttle_tier_options() -> Vec<String> {
    vec![
        "关闭（不限制后台进程）".into(),
        "系统维护限流（推荐 · 索引/更新/遥测）".into(),
        "深度限流（系统维护 + 后台浏览器/下载/聊天）".into(),
    ]
}

fn xbox_on_demand_options() -> Vec<String> {
    vec![
        "关闭（保持系统默认）".into(),
        "仅快速截屏 / Game Bar（进游戏拉起 · 退出关闭）".into(),
        "快速截屏 + 退出清理 Xbox 托盘后台".into(),
    ]
}

fn format_xbox_status_line(st: &XboxCaptureStatus) -> String {
    let reg = if st.capture_reg_enabled {
        "截屏开关已开"
    } else {
        "截屏开关已关"
    };
    let svc = if st.bcast_service_running {
        "BcastDVR 运行中"
    } else {
        "BcastDVR 已停止"
    };
    let replay = if st.historical_capture_enabled {
        " · 后台回放开"
    } else {
        " · 后台回放关"
    };
    let tray = if st.running_tray_procs > 0 {
        format!(" · Xbox 托盘 {} 个", st.running_tray_procs)
    } else {
        String::new()
    };
    let state_tag = if st.capture_reg_enabled || st.bcast_service_running || st.running_capture_procs > 0 {
        "运行中"
    } else {
        "已休眠"
    };
    format!(
        "{state_tag} · {reg}{replay} · {svc} · 覆盖层 {} 个进程{tray}（不触碰登录与基础服务）",
        st.running_capture_procs
    )
}

fn turbo_options() -> Vec<String> {
    vec![
        "保持系统默认".into(),
        "游戏锁频 3600 MHz（推荐降 CPU 温）".into(),
        "满血全频睿频（吃 CPU 网游）".into(),
        "能效优先睿频".into(),
    ]
}

fn turbo_to_idx(t: Option<&str>) -> usize {
    match t {
        Some("gaming") => 1,
        Some("full") => 2,
        Some("efficient") => 3,
        _ => 0,
    }
}

fn idx_to_turbo(idx: Option<usize>) -> Option<String> {
    match idx {
        Some(1) => Some("gaming".into()),
        Some(2) => Some("full".into()),
        Some(3) => Some("efficient".into()),
        _ => None,
    }
}

fn perf_mode_options(hunter_supported: bool) -> Vec<String> {
    if hunter_supported {
        vec![
            "狂战模式".into(),
            "性能模式".into(),
            "智能模式".into(),
            "不切换硬件模式".into(),
        ]
    } else {
        vec![
            "性能模式".into(),
            "智能模式".into(),
            "不切换硬件模式".into(),
        ]
    }
}

fn perf_mode_to_idx(mode: Option<&str>, hunter_supported: bool) -> usize {
    if hunter_supported {
        match mode {
            Some("Hunter") => 0,
            Some("Performance") => 1,
            Some("Smart") => 2,
            _ => 3,
        }
    } else {
        match mode {
            Some("Performance") | Some("Hunter") => 0,
            Some("Smart") => 1,
            _ => 2,
        }
    }
}

fn idx_to_perf_mode(idx: Option<usize>, hunter_supported: bool) -> Option<String> {
    if hunter_supported {
        match idx {
            Some(0) => Some("Hunter".into()),
            Some(1) => Some("Performance".into()),
            Some(2) => Some("Smart".into()),
            _ => None,
        }
    } else {
        match idx {
            Some(0) => Some("Performance".into()),
            Some(1) => Some("Smart".into()),
            _ => None,
        }
    }
}

fn gear_to_idx(g: Option<u8>) -> usize {
    match g {
        Some(v) if (1..=5).contains(&v) => v as usize,
        _ => 0,
    }
}

fn idx_to_gear(idx: Option<usize>) -> Option<u8> {
    match idx {
        Some(1..=5) => Some(idx.unwrap() as u8),
        _ => None,
    }
}

fn format_timestamp_ms(ms: u64) -> String {
    if ms == 0 {
        return "—".into();
    }
    let secs = (ms / 1000) as i64;
    let nsecs = ((ms % 1000) * 1_000_000) as u32;
    chrono::DateTime::from_timestamp(secs, nsecs)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "—".into())
}

fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn mode_display(mode: Option<&str>, gear: Option<u8>) -> String {
    match mode {
        Some("Hunter") => match gear {
            Some(g) => format!("狂战 {g} 档"),
            None => "狂战·跟随默认".into(),
        },
        Some("Performance") => "性能模式".into(),
        Some("Smart") => "智能模式".into(),
        _ => "不切换".into(),
    }
}

fn persist_and_notify_cfg(cfg: &GameModeConfig) -> Result<(), String> {
    app_profiles::save_config(cfg)?;
    crate::reactor::notify_refresh();
    Ok(())
}

fn persist_and_notify_hud(cfg: &GameModeConfig) -> Result<(), String> {
    app_profiles::save_config(cfg)?;
    crate::reactor::notify_hud_sync();
    Ok(())
}

fn section_glyph(sec_id: &str) -> &'static str {
    match sec_id {
        "fps" => "\u{E9D9}",
        "cpu" => "\u{E950}",
        "gpu" => "\u{F211}",
        "vram" => "\u{E964}",
        "sys" => "\u{E7F8}",
        _ => "\u{E713}",
    }
}

struct UnifiedProcessRow<'a> {
    exe_name: String,
    rule: Option<&'a AppProfileRule>,
    hist: Option<&'a ProcessHistoryEntry>,
}

impl GameModeState {
    pub(super) fn ensure_loaded(&mut self, ctx: &ComponentContext<MainWindow>) {
        if !self.loaded {
            self.loaded = true;
            self.start_refresh(ctx);
        }
    }

    pub(super) fn start_refresh(&self, ctx: &ComponentContext<MainWindow>) {
        let done = ctx.completion();
        std::thread::spawn(move || {
            let history = app_profiles::list_history();
            let sessions = app_profiles::list_sessions();
            let running = app_profiles::list_running_processes();
            let live = app_profiles::read_live_status();
            let xbox_status = game_tuning::query_xbox_capture_status();
            let _ = done.complete(MainMsg::GameMode(GameModeMsg::DataReady {
                history,
                sessions,
                running,
                live,
                xbox_status,
            }));
        });
    }

    pub(super) fn update(
        &mut self,
        msg: GameModeMsg,
        snap: &mut AppSnapshot,
        ctx: &ComponentContext<MainWindow>,
    ) -> (Option<String>, Option<String>) {
        let highest_hz = snap.display.info.as_ref().map(|i| i.highest_hz);
        match msg {
            GameModeMsg::SelectTab(tab) => {
                self.tab = tab;
                if tab == GameModeTab::Profiles {
                    self.sync_selected_profile(snap);
                }
                (None, None)
            }
            GameModeMsg::Refresh => {
                self.start_refresh(ctx);
                (None, None)
            }
            GameModeMsg::DataReady {
                history,
                sessions,
                running,
                live,
                xbox_status,
            } => {
                self.history = history;
                self.sessions = sessions;
                self.live = live.clone();
                self.running = running;
                self.xbox_status = xbox_status;
                self.unified_cache.get_mut().valid = false;
                snap.app_profiles.live = live;
                snap.app_profiles.active_exe = snap.app_profiles.live.active_exe.clone();
                (None, None)
            }
            GameModeMsg::XboxQuickWake => {
                if self.xbox_busy {
                    return (None, None);
                }
                self.xbox_busy = true;
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let (_, rep) = game_tuning::apply_xbox_on_demand_enter(1);
                    let status = game_tuning::query_xbox_capture_status();
                    let toast = if rep.services_changed > 0 || rep.reg_changed {
                        "已拉起 Xbox 快速截屏与 BcastDVR 服务（保持后台回放关闭）".into()
                    } else {
                        "Xbox 快速截屏与 BcastDVR 已处于就绪状态".into()
                    };
                    let _ = done.complete(MainMsg::GameMode(GameModeMsg::XboxActionDone {
                        toast,
                        status,
                    }));
                });
                (None, None)
            }
            GameModeMsg::XboxQuickHibernate(mode) => {
                if self.xbox_busy {
                    return (None, None);
                }
                self.xbox_busy = true;
                let eff = mode.clamp(1, 2);
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let rep = game_tuning::apply_xbox_on_demand_exit(eff);
                    let status = game_tuning::query_xbox_capture_status();
                    let toast = format!(
                        "已休眠 Xbox 截屏覆盖层（停止 {} 项捕获服务 · 结束 {} 个闲置进程，保留登录与基础服务）",
                        rep.services_changed, rep.procs_terminated
                    );
                    let _ = done.complete(MainMsg::GameMode(GameModeMsg::XboxActionDone {
                        toast,
                        status,
                    }));
                });
                (None, None)
            }
            GameModeMsg::XboxActionDone { toast, status } => {
                self.xbox_busy = false;
                self.xbox_status = status;
                (None, Some(toast))
            }
            GameModeMsg::ToggleEnabled(on) => {
                if let Err(e) = app_profiles::set_enabled(on) {
                    return (Some(e), None);
                }
                snap.app_profiles.enabled = on;
                crate::reactor::notify_refresh();
                self.start_refresh(ctx);
                (
                    None,
                    Some(if on {
                        "已开启游戏模式监控".into()
                    } else {
                        "已关闭游戏模式监控并停止顶部状态条".into()
                    }),
                )
            }
            GameModeMsg::ToggleAutoFullscreen(on) => {
                let mut cfg = app_profiles::read_config();
                if cfg.auto_fullscreen_detect == on {
                    return (None, None);
                }
                cfg.auto_fullscreen_detect = on;
                if let Err(e) = persist_and_notify_cfg(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (
                    None,
                    Some(if on {
                        "已开启无边框 / 全屏自动加入白名单".into()
                    } else {
                        "已切换为仅手动白名单模式".into()
                    }),
                )
            }
            GameModeMsg::ToggleWaitFullscreen(on) => {
                let mut cfg = app_profiles::read_config();
                if cfg.wait_fullscreen_for_hud == on {
                    return (None, None);
                }
                cfg.wait_fullscreen_for_hud = on;
                if let Err(e) = persist_and_notify_cfg(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (
                    None,
                    Some(if on {
                        "已开启全屏后拉起监控与优化（跳过启动页小窗）".into()
                    } else {
                        "已改为切入白名单窗口立即拉起监控".into()
                    }),
                )
            }
            GameModeMsg::TogglePreview => {
                self.preview_on = !self.preview_on;
                let _ = win32::signal_show_event(if self.preview_on {
                    "Local\\MagicDeckHudPreviewOn"
                } else {
                    "Local\\MagicDeckHudPreviewOff"
                });
                (
                    None,
                    Some(if self.preview_on {
                        "已开启顶部状态条预览".into()
                    } else {
                        "已关闭顶部状态条预览".into()
                    }),
                )
            }
            GameModeMsg::PickExe => {
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let path = win32::pick_program_file("选择要加入白名单的游戏或程序 (.exe)");
                    let _ = done.complete(MainMsg::GameMode(GameModeMsg::ExePicked(path)));
                });
                (None, None)
            }
            GameModeMsg::ExePicked(path) => {
                let Some(p) = path else {
                    return (None, None);
                };
                let rule =
                    app_profiles::make_default_rule(p, ProcessPolicy::Game, None, highest_hz);
                let name = rule.exe_name.clone();
                if let Err(e) = app_profiles::upsert_rule(rule) {
                    return (Some(e), None);
                }
                snap.app_profiles.rules = app_profiles::list_rules();
                crate::reactor::notify_refresh();
                self.start_refresh(ctx);
                (None, Some(format!("已将 {name} 加入白名单")))
            }
            GameModeMsg::SetDefaultProfile(idx) => {
                let Some(i) = idx else {
                    return (None, None);
                };
                let Some(prof) = snap.app_profiles.profiles.get(i) else {
                    return (None, None);
                };
                let mut cfg = app_profiles::read_config();
                if cfg.default_profile_id == prof.id {
                    return (None, None);
                }
                cfg.default_profile_id = prof.id.clone();
                if let Err(e) = persist_and_notify_cfg(&cfg) {
                    return (Some(e), None);
                }
                let name = prof.name.clone();
                snap.app_profiles.config = cfg;
                (None, Some(format!("已将「{name}」设为默认优化方案")))
            }
            GameModeMsg::SelectProfile(idx) => {
                let Some(i) = idx else {
                    return (None, None);
                };
                if let Some(p) = snap.app_profiles.profiles.get(i) {
                    if self.selected_profile_id != p.id {
                        self.selected_profile_id = p.id.clone();
                        self.profile_name_draft = p.name.clone();
                    }
                }
                (None, None)
            }
            GameModeMsg::EditProfileNameDraft(txt) => {
                self.profile_name_draft = txt;
                (None, None)
            }
            GameModeMsg::SaveProfileName => {
                self.sync_selected_profile(snap);
                let new_name = self.profile_name_draft.trim().to_string();
                if new_name.is_empty() {
                    return (Some("方案名称不能为空".into()), None);
                }
                let Some(mut prof) = snap
                    .app_profiles
                    .profiles
                    .iter()
                    .find(|p| p.id == self.selected_profile_id)
                    .cloned()
                else {
                    return (None, None);
                };
                if prof.name == new_name {
                    return (None, None);
                }
                prof.name = new_name.chars().take(28).collect();
                match app_profiles::upsert_profile(prof.clone()) {
                    Ok(list) => {
                        snap.app_profiles.profiles = list;
                        self.profile_name_draft = prof.name.clone();
                        crate::reactor::notify_refresh();
                        (None, Some(format!("已重命名为「{}」", prof.name)))
                    }
                    Err(e) => (Some(e), None),
                }
            }
            GameModeMsg::CreateNewProfile => {
                let count = snap.app_profiles.profiles.iter().filter(|p| !p.builtin).count() + 1;
                let name = format!("自定义方案 {count}");
                match app_profiles::create_custom_profile(None, name) {
                    Ok((created, list)) => {
                        snap.app_profiles.profiles = list;
                        self.selected_profile_id = created.id.clone();
                        self.profile_name_draft = created.name.clone();
                        crate::reactor::notify_refresh();
                        (None, Some(format!("已新建方案「{}」", created.name)))
                    }
                    Err(e) => (Some(e), None),
                }
            }
            GameModeMsg::DuplicateProfile => {
                self.sync_selected_profile(snap);
                let cur = snap
                    .app_profiles
                    .profiles
                    .iter()
                    .find(|p| p.id == self.selected_profile_id)
                    .cloned();
                let name = cur
                    .as_ref()
                    .map(|p| format!("{} · 副本", p.name.chars().take(18).collect::<String>()))
                    .unwrap_or_else(|| "自定义方案".into());
                match app_profiles::create_custom_profile(cur.as_ref(), name) {
                    Ok((created, list)) => {
                        snap.app_profiles.profiles = list;
                        self.selected_profile_id = created.id.clone();
                        self.profile_name_draft = created.name.clone();
                        crate::reactor::notify_refresh();
                        (None, Some(format!("已复制为「{}」", created.name)))
                    }
                    Err(e) => (Some(e), None),
                }
            }
            GameModeMsg::DeleteSelectedProfile => {
                self.sync_selected_profile(snap);
                let target_id = self.selected_profile_id.clone();
                match app_profiles::delete_profile(&target_id) {
                    Ok(list) => {
                        snap.app_profiles.profiles = list;
                        snap.app_profiles.config = app_profiles::read_config();
                        snap.app_profiles.rules = app_profiles::list_rules();
                        self.selected_profile_id.clear();
                        self.sync_selected_profile(snap);
                        crate::reactor::notify_refresh();
                        (None, Some("已删除自定义方案".into()))
                    }
                    Err(e) => (Some(e), None),
                }
            }
            GameModeMsg::ResetSelectedProfile => {
                self.sync_selected_profile(snap);
                let target_id = self.selected_profile_id.clone();
                match app_profiles::reset_builtin_profile(&target_id) {
                    Ok(list) => {
                        snap.app_profiles.profiles = list;
                        if let Some(p) = snap
                            .app_profiles
                            .profiles
                            .iter()
                            .find(|p| p.id == target_id)
                        {
                            self.profile_name_draft = p.name.clone();
                        }
                        crate::reactor::notify_refresh();
                        (None, Some("已恢复内置方案默认参数".into()))
                    }
                    Err(e) => (Some(e), None),
                }
            }
            GameModeMsg::SetSelectedAsDefaultProfile => {
                self.sync_selected_profile(snap);
                let Some(prof) = snap
                    .app_profiles
                    .profiles
                    .iter()
                    .find(|p| p.id == self.selected_profile_id)
                    .cloned()
                else {
                    return (None, None);
                };
                let mut cfg = app_profiles::read_config();
                if cfg.default_profile_id == prof.id {
                    return (None, None);
                }
                cfg.default_profile_id = prof.id.clone();
                if let Err(e) = persist_and_notify_cfg(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, Some(format!("已将「{}」设为全局默认方案", prof.name)))
            }
            GameModeMsg::EditSelectedProfile(edit) => {
                self.sync_selected_profile(snap);
                let Some(mut prof) = snap
                    .app_profiles
                    .profiles
                    .iter()
                    .find(|p| p.id == self.selected_profile_id)
                    .cloned()
                else {
                    return (None, None);
                };
                let before = prof.clone();
                match edit {
                    ProfileFieldEdit::PerfMode(idx) => {
                        let next = idx_to_perf_mode(idx, snap.performance.hunter_supported);
                        prof.perf_mode = next;
                        if prof.perf_mode.as_deref() != Some("Hunter") {
                            prof.hunter_gear = None;
                        }
                    }
                    ProfileFieldEdit::HunterGear(idx) => {
                        prof.hunter_gear = idx_to_gear(idx);
                    }
                    ProfileFieldEdit::AcPerfPlan(on) => prof.ac_perf_plan = on,
                    ProfileFieldEdit::TurboMode(idx) => prof.turbo_mode = idx_to_turbo(idx),
                    ProfileFieldEdit::NvMaxPerf(on) => prof.nv_max_perf = on,
                    ProfileFieldEdit::AutoHighHz(on) => prof.auto_high_hz = on,
                    ProfileFieldEdit::BoostPriority(on) => prof.boost_priority = on,
                    ProfileFieldEdit::PinGamePCores(on) => prof.pin_game_p_cores = on,
                    ProfileFieldEdit::HighResTimer(on) => prof.high_res_timer = on,
                    ProfileFieldEdit::MemoryTrimTier(idx) => {
                        let tier = idx.unwrap_or(0).min(3) as u8;
                        prof.memory_trim_tier = tier;
                        prof.memory_trim_on_launch = tier > 0;
                    }
                    ProfileFieldEdit::AutoStandbyGuard(on) => prof.auto_standby_guard = on,
                    ProfileFieldEdit::BgThrottleTier(idx) => {
                        prof.bg_throttle_tier = idx.unwrap_or(0).min(2) as u8;
                    }
                    ProfileFieldEdit::SuppressNotifications(on) => prof.suppress_notifications = on,
                    ProfileFieldEdit::ForceEnglishIme(on) => prof.force_english_ime = on,
                    ProfileFieldEdit::KeepAwake(on) => prof.keep_awake = on,
                    ProfileFieldEdit::LockWinKey(on) => prof.lock_win_key = on,
                    ProfileFieldEdit::XboxOnDemandMode(idx) => {
                        prof.xbox_on_demand_mode = idx.unwrap_or(0).min(2) as u8;
                    }
                }
                if prof == before {
                    return (None, None);
                }
                match app_profiles::upsert_profile(prof) {
                    Ok(list) => {
                        snap.app_profiles.profiles = list;
                        crate::reactor::notify_refresh();
                        (None, None)
                    }
                    Err(e) => (Some(e), None),
                }
            }
            GameModeMsg::SetGracePeriod(idx) => {
                let mut cfg = app_profiles::read_config();
                cfg.exit_grace_secs = idx
                    .and_then(|i| GRACE_CHOICES.get(i).copied())
                    .unwrap_or(4);
                if let Err(e) = persist_and_notify_cfg(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::ToggleGlobalEtw(on) => {
                let mut cfg = app_profiles::read_config();
                cfg.etw_enabled = on;
                if let Err(e) = persist_and_notify_cfg(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                self.start_refresh(ctx);
                (None, None)
            }
            GameModeMsg::ToggleGlobalHud(on) => {
                let mut cfg = app_profiles::read_config();
                cfg.hud_enabled = on;
                if let Err(e) = persist_and_notify_cfg(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::ToggleHudAnchorWindow(on) => {
                let mut cfg = app_profiles::read_config();
                if cfg.hud_anchor_game_window == on {
                    return (None, None);
                }
                cfg.hud_anchor_game_window = on;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::ToggleKeepHud(on) => {
                let mut cfg = app_profiles::read_config();
                cfg.keep_hud_while_running = on;
                if let Err(e) = persist_and_notify_cfg(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::ToggleLaunchOsd(on) => {
                let mut cfg = app_profiles::read_config();
                if cfg.launch_osd_enabled == on {
                    return (None, None);
                }
                cfg.launch_osd_enabled = on;
                if let Err(e) = persist_and_notify_cfg(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::ToggleHotkey(on) => {
                let mut cfg = app_profiles::read_config();
                cfg.hud_hotkey_enabled = on;
                if let Err(e) = persist_and_notify_cfg(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::ToggleRecordHistory(on) => {
                let mut cfg = app_profiles::read_config();
                cfg.record_history = on;
                if let Err(e) = persist_and_notify_cfg(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetHudStyle(idx) => {
                let Some(i) = idx else {
                    return (None, None);
                };
                let target = HudStyle::from_index(i);
                let mut cfg = app_profiles::read_config();
                if cfg.hud_style == target {
                    return (None, None);
                }
                cfg.hud_style = target;
                cfg.hud_position = target.normalize_position(cfg.hud_position);
                cfg.hud_offset_x = 0;
                cfg.hud_offset_y = 0;
                if target != HudStyle::TopStrip && cfg.hud_opacity_pct < 15 {
                    cfg.hud_opacity_pct = if cfg.hud_opacity_pct == 0 { 72 } else { 15 };
                }
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetHudPosition(idx) => {
                let Some(i) = idx else {
                    return (None, None);
                };
                let mut cfg = app_profiles::read_config();
                let supported = cfg.hud_style.supported_positions();
                let Some(&target) = supported.get(i) else {
                    return (None, None);
                };
                if cfg.hud_style.normalize_position(cfg.hud_position) == target {
                    return (None, None);
                }
                cfg.hud_position = target;
                cfg.hud_offset_x = 0;
                cfg.hud_offset_y = 0;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetHudOffsetX(dx) => {
                let clamped = dx.clamp(-300, 300);
                let mut cfg = app_profiles::read_config();
                if cfg.hud_offset_x == clamped {
                    return (None, None);
                }
                cfg.hud_offset_x = clamped;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetHudOffsetY(dy) => {
                let clamped = dy.clamp(-200, 200);
                let mut cfg = app_profiles::read_config();
                if cfg.hud_offset_y == clamped {
                    return (None, None);
                }
                cfg.hud_offset_y = clamped;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::ResetHudOffset => {
                let mut cfg = app_profiles::read_config();
                if cfg.hud_offset_x == 0 && cfg.hud_offset_y == 0 {
                    return (None, None);
                }
                cfg.hud_offset_x = 0;
                cfg.hud_offset_y = 0;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::ToggleColoredLabels(on) => {
                let mut cfg = app_profiles::read_config();
                if cfg.hud_colored_labels == on {
                    return (None, None);
                }
                cfg.hud_colored_labels = on;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetHudRefresh(idx) => {
                let mut cfg = app_profiles::read_config();
                let next = idx
                    .and_then(|i| HUD_REFRESH_OPTIONS.get(i).map(|&(ms, _)| ms))
                    .unwrap_or(1000);
                if cfg.hud_refresh_ms == next {
                    return (None, None);
                }
                cfg.hud_refresh_ms = next;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::ToggleReduceMotion(on) => {
                let mut cfg = app_profiles::read_config();
                if cfg.hud_reduce_motion == on {
                    return (None, None);
                }
                cfg.hud_reduce_motion = on;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetHudOpacity(pct) => {
                let mut cfg = app_profiles::read_config();
                let min_op = if cfg.hud_style == HudStyle::TopStrip {
                    0
                } else {
                    15
                };
                let clamped = pct.clamp(min_op, 100);
                if cfg.hud_opacity_pct == clamped {
                    return (None, None);
                }
                cfg.hud_opacity_pct = clamped;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetHudFontFamily(idx) => {
                let mut cfg = app_profiles::read_config();
                let next = idx
                    .and_then(|i| HUD_FONT_OPTIONS.get(i).map(|&(fam, _)| fam.to_string()))
                    .unwrap_or_else(|| "Segoe UI Variable Text".into());
                if cfg.hud_font_family == next {
                    return (None, None);
                }
                cfg.hud_font_family = next;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetHudFontSize(sz) => {
                let clamped = sz.clamp(10, 18);
                let mut cfg = app_profiles::read_config();
                if cfg.hud_font_size == clamped {
                    return (None, None);
                }
                cfg.hud_font_size = clamped;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::ToggleTempWarn(on) => {
                let mut cfg = app_profiles::read_config();
                if cfg.temp_warn_enabled == on {
                    return (None, None);
                }
                cfg.temp_warn_enabled = on;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetTempWarnC(val) => {
                let warn = val.clamp(60, 105);
                let mut cfg = app_profiles::read_config();
                let hot = cfg.temp_hot_c.clamp(warn.saturating_add(5), 115);
                if cfg.temp_warn_c == warn && cfg.temp_hot_c == hot {
                    return (None, None);
                }
                cfg.temp_warn_c = warn;
                cfg.temp_hot_c = hot;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetTempHotC(val) => {
                let mut cfg = app_profiles::read_config();
                let min_hot = cfg.temp_warn_c.clamp(60, 105).saturating_add(5);
                let hot = val.clamp(min_hot, 115);
                if cfg.temp_hot_c == hot {
                    return (None, None);
                }
                cfg.temp_hot_c = hot;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetFpsWarnPolicy(idx) => {
                let Some(i) = idx else {
                    return (None, None);
                };
                let target = FpsWarnPolicy::from_index(i);
                let mut cfg = app_profiles::read_config();
                if cfg.fps_warn_policy == target {
                    return (None, None);
                }
                cfg.fps_warn_policy = target;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetFpsWarnFps(val) => {
                let warn = val.clamp(20, 240);
                let mut cfg = app_profiles::read_config();
                let crit = cfg.fps_crit_fps.clamp(10, warn.saturating_sub(5).max(10));
                if cfg.fps_warn_fps == warn && cfg.fps_crit_fps == crit {
                    return (None, None);
                }
                cfg.fps_warn_fps = warn;
                cfg.fps_crit_fps = crit;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetFpsCritFps(val) => {
                let mut cfg = app_profiles::read_config();
                let max_crit = cfg.fps_warn_fps.clamp(20, 240).saturating_sub(5).max(10);
                let crit = val.clamp(10, max_crit);
                if cfg.fps_crit_fps == crit {
                    return (None, None);
                }
                cfg.fps_crit_fps = crit;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetCpuTempSource(idx) => {
                let mut cfg = app_profiles::read_config();
                let target = CpuTempSource::from_index(idx.unwrap_or(0));
                if cfg.cpu_temp_source == target {
                    return (None, None);
                }
                cfg.cpu_temp_source = target;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::SetCpuPowerSource(idx) => {
                let mut cfg = app_profiles::read_config();
                let target = CpuPowerSource::from_index(idx.unwrap_or(0));
                if cfg.cpu_power_source == target {
                    return (None, None);
                }
                cfg.cpu_power_source = target;
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::ToggleAdvancedBehavior => {
                self.advanced_behavior_open = !self.advanced_behavior_open;
                (None, None)
            }
            GameModeMsg::ToggleSessionsExpanded => {
                self.sessions_expanded = !self.sessions_expanded;
                (None, None)
            }
            GameModeMsg::ToggleSectionExpanded(id) => {
                if !self.expanded_sections.remove(&id) {
                    self.expanded_sections.insert(id);
                }
                (None, None)
            }
            GameModeMsg::ToggleExpandAllSections => {
                let all_ids: Vec<String> = snap
                    .app_profiles
                    .config
                    .normalized_hud_layout()
                    .into_iter()
                    .map(|s| s.id)
                    .collect();
                if self.expanded_sections.len() >= all_ids.len() {
                    self.expanded_sections.clear();
                } else {
                    self.expanded_sections = all_ids.into_iter().collect();
                }
                (None, None)
            }
            GameModeMsg::ToggleRunningExpanded => {
                self.running_expanded = !self.running_expanded;
                if self.running_expanded {
                    self.start_refresh(ctx);
                }
                (None, None)
            }
            GameModeMsg::ToggleSection { id, on } => {
                let mut cfg = app_profiles::read_config();
                cfg.set_hud_section_enabled(&id, on);
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::MoveSection { id, delta } => {
                let mut cfg = app_profiles::read_config();
                cfg.move_hud_section(&id, delta);
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::ToggleItem { section, item, on } => {
                let mut cfg = app_profiles::read_config();
                cfg.set_hud_item_enabled(&section, &item, on);
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::MoveItem {
                section,
                item,
                delta,
            } => {
                let mut cfg = app_profiles::read_config();
                cfg.move_hud_item(&section, &item, delta);
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, None)
            }
            GameModeMsg::ResetHudLayout => {
                let mut cfg = app_profiles::read_config();
                cfg.reset_hud_layout();
                if let Err(e) = persist_and_notify_hud(&cfg) {
                    return (Some(e), None);
                }
                snap.app_profiles.config = cfg;
                (None, Some("已恢复顶部状态条默认分区与顺序".into()))
            }
            GameModeMsg::ToggleProcessAllowed {
                exe_name,
                title,
                on,
            } => {
                let cur_allowed = snap
                    .app_profiles
                    .rules
                    .iter()
                    .find(|r| r.exe_name.eq_ignore_ascii_case(&exe_name))
                    .is_some_and(|r| r.policy != ProcessPolicy::Ignore);
                if cur_allowed == on {
                    return (None, None);
                }
                let target_policy = if on {
                    ProcessPolicy::Game
                } else {
                    ProcessPolicy::Ignore
                };
                self.apply_policy_change(exe_name.clone(), title, target_policy, snap, ctx, highest_hz)
                    .map(|_| {
                        (
                            None,
                            Some(if on {
                                format!("已允许 {exe_name}（白名单）")
                            } else {
                                format!("已拉黑 {exe_name}（不再弹出悬浮条）")
                            }),
                        )
                    })
                    .unwrap_or_else(|e| (Some(e), None))
            }
            GameModeMsg::SetRulePolicy { exe, title, idx } => {
                let Some(i) = idx else {
                    return (None, None);
                };
                let target_policy = ProcessPolicy::from_index(i);
                let unchanged = snap
                    .app_profiles
                    .rules
                    .iter()
                    .find(|r| r.exe_name.eq_ignore_ascii_case(&exe))
                    .is_some_and(|r| r.policy == target_policy);
                if unchanged {
                    return (None, None);
                }
                self.apply_policy_change(exe, title, target_policy, snap, ctx, highest_hz)
                    .map(|_| (None, None))
                    .unwrap_or_else(|e| (Some(e), None))
            }
            GameModeMsg::SetRuleProfile { exe, idx } => {
                let Some(i) = idx else {
                    return (None, None);
                };
                // Index 0 = reserved "默认方案" (follow global default), 1.. = explicit profile
                let target_pid = if i == 0 {
                    None
                } else {
                    snap.app_profiles
                        .profiles
                        .get(i - 1)
                        .map(|p| p.id.clone())
                };
                let mut rules = app_profiles::list_rules();
                if let Some(r) = rules
                    .iter_mut()
                    .find(|r| r.exe_name.eq_ignore_ascii_case(&exe))
                {
                    if r.profile_id == target_pid {
                        return (None, None);
                    }
                    r.profile_id = target_pid;
                    r.hunter_gear = None;
                }
                if let Err(e) = app_profiles::save_rules(&rules) {
                    return (Some(e), None);
                }
                snap.app_profiles.rules = rules;
                crate::reactor::notify_refresh();
                (None, None)
            }
            GameModeMsg::ToggleRuleEtw(exe) => {
                let mut rules = app_profiles::list_rules();
                if let Some(r) = rules
                    .iter_mut()
                    .find(|r| r.exe_name.eq_ignore_ascii_case(&exe))
                {
                    r.etw_enabled = !r.etw_enabled;
                }
                if let Err(e) = app_profiles::save_rules(&rules) {
                    return (Some(e), None);
                }
                snap.app_profiles.rules = rules;
                crate::reactor::notify_refresh();
                (None, None)
            }
            GameModeMsg::RemoveProcess(exe) => {
                if let Err(e) = app_profiles::remove_rule(&exe) {
                    return (Some(e), None);
                }
                let _ = app_profiles::remove_history_entry(&exe);
                snap.app_profiles.rules = app_profiles::list_rules();
                self.history = app_profiles::list_history();
                self.unified_cache.get_mut().valid = false;
                crate::reactor::notify_refresh();
                (None, None)
            }
            GameModeMsg::QuickAdd {
                exe_name,
                title,
                policy,
            } => {
                let rule =
                    app_profiles::make_default_rule(exe_name.clone(), policy, title, highest_hz);
                if let Err(e) = app_profiles::upsert_rule(rule) {
                    return (Some(e), None);
                }
                snap.app_profiles.rules = app_profiles::list_rules();
                crate::reactor::notify_refresh();
                (
                    None,
                    Some(format!("已将 {exe_name} 设为「{}」", policy.label())),
                )
            }
            GameModeMsg::ClearHistory => {
                if let Err(e) = app_profiles::clear_history() {
                    return (Some(e), None);
                }
                self.history.clear();
                self.unified_cache.get_mut().valid = false;
                (None, Some("已清空悬浮框历史记录".into()))
            }
            GameModeMsg::ClearSessions => {
                if let Err(e) = app_profiles::clear_sessions() {
                    return (Some(e), None);
                }
                self.sessions.clear();
                (None, Some("已清空触发会话记录".into()))
            }
        }
    }

    fn sync_selected_profile(&mut self, snap: &AppSnapshot) {
        let valid = !self.selected_profile_id.is_empty()
            && snap
                .app_profiles
                .profiles
                .iter()
                .any(|p| p.id == self.selected_profile_id);
        if !valid {
            if let Some(p) = snap
                .app_profiles
                .profiles
                .iter()
                .find(|p| p.id == snap.app_profiles.config.default_profile_id)
                .or_else(|| snap.app_profiles.profiles.first())
            {
                self.selected_profile_id = p.id.clone();
                self.profile_name_draft = p.name.clone();
            }
        }
    }

    fn apply_policy_change(
        &self,
        exe_name: String,
        title: Option<String>,
        target_policy: ProcessPolicy,
        snap: &mut AppSnapshot,
        ctx: &ComponentContext<MainWindow>,
        highest_hz: Option<u32>,
    ) -> Result<(), String> {
        let mut rules = app_profiles::list_rules();
        if let Some(r) = rules
            .iter_mut()
            .find(|r| r.exe_name.eq_ignore_ascii_case(&exe_name))
        {
            r.policy = target_policy;
            if r.policy.wants_perf() && r.performance_mode.is_none() {
                r.performance_mode = Some(if snap.performance.hunter_supported {
                    snap.app_profiles.config.default_perf_mode.clone()
                } else {
                    "Performance".into()
                });
            }
            if r.policy == ProcessPolicy::Ignore || r.policy == ProcessPolicy::PerfOnly {
                r.etw_enabled = false;
            } else if matches!(r.policy, ProcessPolicy::Game | ProcessPolicy::HudOnly) {
                r.etw_enabled = true;
            }
            app_profiles::save_rules(&rules)?;
        } else {
            let rule =
                app_profiles::make_default_rule(exe_name, target_policy, title, highest_hz);
            app_profiles::upsert_rule(rule)?;
            rules = app_profiles::list_rules();
        }
        snap.app_profiles.rules = rules;
        crate::reactor::notify_refresh();
        self.start_refresh(ctx);
        Ok(())
    }

    fn refresh_unified_cache(&self, rules: &[AppProfileRule]) {
        let fp = compute_unified_fingerprint(rules, &self.history);
        let mut cache = self.unified_cache.borrow_mut();
        if cache.valid
            && cache.fingerprint == fp
            && cache.rules_len == rules.len()
            && cache.hist_len == self.history.len()
        {
            return;
        }
        let mut hist_by_key: HashMap<String, usize> = HashMap::with_capacity(self.history.len());
        for (hi, h) in self.history.iter().enumerate() {
            hist_by_key
                .entry(h.exe_name.to_ascii_lowercase())
                .or_insert(hi);
        }
        let mut seen_exe: HashSet<String> = HashSet::with_capacity(rules.len() + self.history.len());
        let mut rows: Vec<CachedUnifiedRowIdx> = Vec::with_capacity(rules.len() + self.history.len());
        for (ri, rule) in rules.iter().enumerate() {
            let key = rule.exe_name.to_ascii_lowercase();
            if seen_exe.insert(key.clone()) {
                let hist_idx = hist_by_key.get(&key).copied();
                rows.push(CachedUnifiedRowIdx {
                    rule_idx: Some(ri),
                    hist_idx,
                });
            }
        }
        for (hi, h) in self.history.iter().enumerate() {
            let key = h.exe_name.to_ascii_lowercase();
            if seen_exe.insert(key) {
                rows.push(CachedUnifiedRowIdx {
                    rule_idx: None,
                    hist_idx: Some(hi),
                });
            }
        }
        rows.sort_by(|a, b| {
            let a_black = a
                .rule_idx
                .is_some_and(|i| rules[i].policy == ProcessPolicy::Ignore);
            let b_black = b
                .rule_idx
                .is_some_and(|i| rules[i].policy == ProcessPolicy::Ignore);
            a_black
                .cmp(&b_black)
                .then_with(|| {
                    let at = a.hist_idx.map(|i| self.history[i].last_seen_ms).unwrap_or(0);
                    let bt = b.hist_idx.map(|i| self.history[i].last_seen_ms).unwrap_or(0);
                    bt.cmp(&at)
                })
                .then_with(|| {
                    let ae = match (a.rule_idx, a.hist_idx) {
                        (Some(i), _) => rules[i].exe_name.as_str(),
                        (None, Some(i)) => self.history[i].exe_name.as_str(),
                        (None, None) => "",
                    };
                    let be = match (b.rule_idx, b.hist_idx) {
                        (Some(i), _) => rules[i].exe_name.as_str(),
                        (None, Some(i)) => self.history[i].exe_name.as_str(),
                        (None, None) => "",
                    };
                    ae.cmp(be)
                })
        });
        cache.valid = true;
        cache.fingerprint = fp;
        cache.rules_len = rules.len();
        cache.hist_len = self.history.len();
        cache.rows = rows;
    }

    pub(super) fn render(
        &self,
        snap: &AppSnapshot,
        ctx: &mut ViewContext<MainWindow>,
        c: UiColors,
    ) -> Vec<View> {
        let mut out = Vec::new();
        let ap = &snap.app_profiles;
        let cfg = &ap.config;
        let live = &self.live;

        let white_cnt = ap
            .rules
            .iter()
            .filter(|r| r.policy != ProcessPolicy::Ignore)
            .count();
        let black_cnt = ap.rules.len().saturating_sub(white_cnt);

        // ---- Shared Hero Status Card ----
        let (status_brush, status_title, status_sub) = if !ap.enabled {
            (
                c.tertiary,
                "游戏模式监控已关闭".to_string(),
                "开启后支持白名单与无边框/全屏自动识别；待机时零窗口、零 ETW、零采样开销。"
                    .to_string(),
            )
        } else if let Some(ref exe) = live.active_exe {
            let mode_txt = mode_display(live.applied_mode.as_deref(), live.applied_gear);
            let prof_txt = live
                .applied_profile_name
                .as_deref()
                .map(|p| format!("{p} · "))
                .unwrap_or_default();
            let grace = if live.in_grace_period {
                " · 切屏宽限中"
            } else {
                ""
            };
            let title = format!("运行中：{exe}（{prof_txt}{mode_txt}{grace}）");
            let mut sub_parts = Vec::new();
            if let Some(pid) = live.active_pid {
                sub_parts.push(format!("PID {pid}"));
            }
            if live.waiting_for_fullscreen {
                sub_parts.push("优化已生效 · 等待全屏后拉起监控".into());
            } else if !live.etw_status.is_empty() {
                let clean_etw = if live.active_pid.is_some()
                    && live.etw_status.starts_with("ETW 已挂载 PID ")
                {
                    "ETW 已挂载".to_string()
                } else {
                    live.etw_status.clone()
                };
                sub_parts.push(clean_etw);
            } else if live.etw_wanted {
                sub_parts.push("ETW 等待启动".into());
            } else {
                sub_parts.push("ETW 未挂载".into());
            }
            if let Some(mib) = live.last_trimmed_mib {
                if mib >= 1024.0 {
                    sub_parts.push(format!("已释放 {:.2} GB 内存", mib / 1024.0));
                } else if mib >= 1.0 {
                    sub_parts.push(format!("已释放 {:.0} MB 内存", mib));
                }
            }
            if live.throttled_proc_count > 0 {
                sub_parts.push(format!("已限流 {} 个后台进程", live.throttled_proc_count));
            }
            if let Some(ref note) = live.status_note {
                sub_parts.push(note.clone());
            }
            (c.accent, title, sub_parts.join(" · "))
        } else {
            let mode_tag = if cfg.auto_fullscreen_detect {
                "白名单 + 全屏自动识别"
            } else {
                "仅手动白名单"
            };
            (
                c.secondary,
                format!("待命中 · 白名单 {white_cnt} · 黑名单 {black_cnt}"),
                format!("策略：{mode_tag}；当前无游戏运行，顶部状态条与 ETW 保持休眠。"),
            )
        };

        out.push(grouped_card(vec![Border::new()
            .padding(Thickness::new(18.0, 14.0, 18.0, 14.0))
            .content(
                Grid::new()
                    .columns([
                        GridLength::Pixel(ICON_COL_W),
                        GridLength::Star(1.0),
                        GridLength::Auto,
                    ])
                    .column_spacing(14.0)
                    .children((
                        FontIcon::new()
                            .glyph("\u{E7FC}")
                            .font_size(18.0)
                            .foreground(status_brush)
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0),
                        StackPanel::new()
                            .spacing(3.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1)
                            .children((
                                TextBlock::new()
                                    .text(status_title)
                                    .font_size(14.5)
                                    .font_weight(FontWeight::SEMI_BOLD)
                                    .text_wrapping(TextWrapping::Wrap),
                                TextBlock::new()
                                    .text(status_sub)
                                    .font_size(12.0)
                                    .foreground(c.secondary)
                                    .text_wrapping(TextWrapping::Wrap),
                            )),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(8.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(2)
                            .children((
                                hand_btn_wide(
                                    if self.preview_on {
                                        "停止预览"
                                    } else {
                                        "预览顶部条"
                                    },
                                    self.preview_on,
                                    true,
                                    96.0,
                                    ctx.message(MainMsg::GameMode(GameModeMsg::TogglePreview)),
                                ),
                                hand_btn_wide(
                                    "刷新",
                                    false,
                                    true,
                                    60.0,
                                    ctx.message(MainMsg::GameMode(GameModeMsg::Refresh)),
                                ),
                                hand_btn_wide(
                                    "添加 .exe…",
                                    true,
                                    true,
                                    92.0,
                                    ctx.message(MainMsg::GameMode(GameModeMsg::PickExe)),
                                ),
                            )),
                    )),
            )
            .into()]));

        // ---- Native Fluent Segmented 4-Tab Switcher ----
        let tabs = [
            (GameModeTab::General, "策略与名单"),
            (GameModeTab::Profiles, "方案管理"),
            (GameModeTab::Appearance, "外观与采样"),
            (GameModeTab::Layout, "显示项与排序"),
        ];
        let tab_btns: Vec<View> = tabs
            .into_iter()
            .map(|(t, label)| {
                let active = self.tab == t;
                // Key by style so Accent <-> Subtle never drops WinUI 3 rounded corners.
                let style_key = if active { "t-acc" } else { "t-sub" };
                hand_wrap(Grid::new().keyed_children([keyed(
                    style_key,
                    Button::new()
                        .style(if active {
                            ButtonStyle::Accent
                        } else {
                            ButtonStyle::Subtle
                        })
                        .min_width(104.0)
                        .height(32.0)
                        .content(label.to_string())
                        .on_click(ctx.message(MainMsg::GameMode(GameModeMsg::SelectTab(t)))),
                )]))
                .into()
            })
            .collect();
        out.push(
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
                        .children(tab_btns),
                )
                .into(),
        );

        match self.tab {
            GameModeTab::General => self.render_general_tab(&mut out, snap, ctx, c),
            GameModeTab::Profiles => self.render_profiles_tab(&mut out, snap, ctx, c),
            GameModeTab::Appearance => self.render_appearance_tab(&mut out, snap, ctx, c),
            GameModeTab::Layout => self.render_layout_tab(&mut out, snap, ctx, c),
        }

        out
    }

    fn render_profiles_tab(
        &self,
        out: &mut Vec<View>,
        snap: &AppSnapshot,
        ctx: &mut ViewContext<MainWindow>,
        c: UiColors,
    ) {
        let ap = &snap.app_profiles;
        let profiles = &ap.profiles;
        if profiles.is_empty() {
            return;
        }
        let sel_idx = profiles
            .iter()
            .position(|p| p.id == self.selected_profile_id)
            .or_else(|| {
                profiles
                    .iter()
                    .position(|p| p.id == ap.config.default_profile_id)
            })
            .unwrap_or(0);
        let prof: &OptimizationProfile = &profiles[sel_idx];
        let is_default = ap.config.default_profile_id == prof.id;
        let bound_count = ap
            .rules
            .iter()
            .filter(|r| r.profile_id.as_deref() == Some(prof.id.as_str()))
            .count();
        let name_val = if self.selected_profile_id == prof.id && !self.profile_name_draft.is_empty()
        {
            self.profile_name_draft.clone()
        } else {
            prof.name.clone()
        };

        let mut header_rows: Vec<View> = vec![
            Border::new()
                .padding(Thickness::new(18.0, 12.0, 18.0, 12.0))
                .content(
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(12.0)
                        .children((
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(10.0)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(0)
                                .children((
                                    FontIcon::new()
                                        .glyph("\u{E9E9}")
                                        .font_size(17.0)
                                        .foreground(c.accent)
                                        .vertical_alignment(VerticalAlignment::Center),
                                    Grid::new()
                                        .vertical_alignment(VerticalAlignment::Center)
                                        .keyed_children([keyed(
                                            format!("prof-sel-{}", profiles.len()),
                                            ComboBox::new()
                                                .width(220.0)
                                                .items_source(
                                                    profiles
                                                        .iter()
                                                        .map(|p| {
                                                            if p.id == ap.config.default_profile_id
                                                            {
                                                                format!("{}（默认）", p.name)
                                                            } else {
                                                                p.name.clone()
                                                            }
                                                        })
                                                        .collect::<Vec<_>>(),
                                                )
                                                .selected_index(Some(sel_idx))
                                                .on_selection_changed(ctx.callback(|idx| {
                                                    MainMsg::GameMode(GameModeMsg::SelectProfile(
                                                        idx,
                                                    ))
                                                })),
                                        )]),
                                )),
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(6.0)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(1)
                                .children((
                                    hand_btn_wide(
                                        if is_default { "当前默认" } else { "设为默认" },
                                        !is_default,
                                        !is_default,
                                        80.0,
                                        ctx.message(MainMsg::GameMode(
                                            GameModeMsg::SetSelectedAsDefaultProfile,
                                        )),
                                    ),
                                    hand_btn_wide(
                                        "新建方案",
                                        false,
                                        true,
                                        80.0,
                                        ctx.message(MainMsg::GameMode(
                                            GameModeMsg::CreateNewProfile,
                                        )),
                                    ),
                                    hand_btn_wide(
                                        "复制",
                                        false,
                                        true,
                                        58.0,
                                        ctx.message(MainMsg::GameMode(
                                            GameModeMsg::DuplicateProfile,
                                        )),
                                    ),
                                    if prof.builtin {
                                        hand_btn_wide(
                                            "恢复默认",
                                            false,
                                            true,
                                            80.0,
                                            ctx.message(MainMsg::GameMode(
                                                GameModeMsg::ResetSelectedProfile,
                                            )),
                                        )
                                    } else {
                                        hand_btn_wide(
                                            "删除",
                                            false,
                                            true,
                                            58.0,
                                            ctx.message(MainMsg::GameMode(
                                                GameModeMsg::DeleteSelectedProfile,
                                            )),
                                        )
                                    },
                                )),
                        )),
                )
                .into(),
        ];

        let kind_tag = if prof.builtin { "内置方案" } else { "自定义方案" };
        let usage_sub = format!(
            "{kind_tag} · 已开启 {} 项优化 · {}{}",
            prof.enabled_tuning_count(),
            if is_default {
                "全局默认方案"
            } else {
                "按进程选用"
            },
            if bound_count > 0 {
                format!(" · {bound_count} 个进程单独指定")
            } else {
                String::new()
            }
        );

        header_rows.push(
            Border::new()
                .padding(Thickness::new(18.0, 11.0, 18.0, 11.0))
                .content(
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(12.0)
                        .children((
                            StackPanel::new()
                                .spacing(2.0)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(0)
                                .children((
                                    TextBlock::new()
                                        .text("方案名称")
                                        .font_size(14.0),
                                    TextBlock::new()
                                        .text(usage_sub)
                                        .font_size(12.0)
                                        .foreground(c.secondary)
                                        .text_wrapping(TextWrapping::Wrap),
                                )),
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(8.0)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(1)
                                .children((
                                    Grid::new().keyed_children([keyed(
                                        format!("prof-name-{}", prof.id),
                                        TextBox::new()
                                            .width(176.0)
                                            .placeholder_text("输入方案名称")
                                            .text(name_val)
                                            .on_text_changed(ctx.callback(|s: Rc<str>| {
                                                MainMsg::GameMode(
                                                    GameModeMsg::EditProfileNameDraft(
                                                        s.to_string(),
                                                    ),
                                                )
                                            })),
                                    )]),
                                    hand_btn_wide(
                                        "保存",
                                        false,
                                        true,
                                        60.0,
                                        ctx.message(MainMsg::GameMode(
                                            GameModeMsg::SaveProfileName,
                                        )),
                                    ),
                                )),
                        )),
                )
                .into(),
        );
        out.push(section_title("优化方案管理（支持自由增删改与单进程绑定）"));
        out.push(grouped_card_with_dividers(header_rows, c));

        // ---- Card 1: Hardware & Power Scheduling ----
        let hunter_ok = snap.performance.hunter_supported;
        let mut hw_rows = vec![setting_combo_row_keyed(
            format!("prof-pm-{}-{hunter_ok}", prof.id),
            "\u{EC4A}",
            "硬件性能模式",
            Some("进入游戏时临时切换笔记本 BIOS 性能模式，退出后自动恢复。"),
            perf_mode_options(hunter_ok),
            Some(perf_mode_to_idx(prof.perf_mode.as_deref(), hunter_ok)),
            c,
            ctx.callback(|idx| {
                MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                    ProfileFieldEdit::PerfMode(idx),
                ))
            }),
        )];
        if hunter_ok && prof.perf_mode.as_deref() == Some("Hunter") {
            hw_rows.push(setting_combo_row_keyed(
                format!("prof-gear-{}", prof.id),
                "\u{E945}",
                "狂战档位",
                Some("可跟随系统当前狂战档位，或为该方案固定 1–5 档。"),
                gear_options(),
                Some(gear_to_idx(prof.hunter_gear)),
                c,
                ctx.callback(|idx| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::HunterGear(idx),
                    ))
                }),
            ));
        }
        hw_rows.extend([
            setting_toggle_row(
                "\u{E945}",
                "插电临时切入 Windows 最佳性能电源模式",
                Some("关闭 PCIe ASPM 防止显卡链路降速，优化大小核调度并减少核心休眠掉帧；退出还原原电源方案。"),
                prof.ac_perf_plan,
                true,
                c,
                ctx.callback(|on| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::AcPerfPlan(on),
                    ))
                }),
            ),
            setting_combo_row_keyed(
                format!("prof-turbo-{}", prof.id),
                "\u{E950}",
                "CPU 睿频策略",
                Some("显卡瓶颈 3A 推荐「游戏锁频 3600 MHz」降温并让功耗给独显；吃 CPU 网游推荐「满血全频」。"),
                turbo_options(),
                Some(turbo_to_idx(prof.turbo_mode.as_deref())),
                c,
                ctx.callback(|idx| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::TurboMode(idx),
                    ))
                }),
            ),
            setting_toggle_row(
                "\u{F211}",
                "NVIDIA 独显临时设为最高性能优先",
                Some("避免菜单或轻负载场景独显瞬间降频导致帧时间波动；退出恢复默认以保证平时进 D3cold 省电。"),
                prof.nv_max_perf,
                true,
                c,
                ctx.callback(|on| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::NvMaxPerf(on),
                    ))
                }),
            ),
            setting_toggle_row(
                "\u{E7F4}",
                "自动切换至屏幕最高刷新率",
                Some("游戏启动时切换至显示器支持的最高刷新率，退出后恢复原刷新率。"),
                prof.auto_high_hz,
                true,
                c,
                ctx.callback(|on| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::AutoHighHz(on),
                    ))
                }),
            ),
        ]);
        out.push(section_title("硬件与供电调度"));
        out.push(grouped_card_with_dividers(hw_rows, c));

        // ---- Card 2: System Low-Latency, Process Throttling & Memory ----
        let sys_rows = vec![
            setting_toggle_row(
                "\u{E9D9}",
                "游戏进程优先调度（关闭 EcoQoS + 提升 I/O）",
                Some("将游戏进程设为高于正常优先级、关闭效能节流并提升磁盘 I/O 优先级；遇内核反作弊自动静默跳过。"),
                prof.boost_priority,
                true,
                c,
                ctx.callback(|on| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::BoostPriority(on),
                    ))
                }),
            ),
            setting_toggle_row(
                "\u{E950}",
                "混合架构 P 核优先调度（软绑大核）",
                Some("在 Intel 大小核 CPU 上通过 CPU Sets 软引导游戏主线程优先使用 P 核，减少跨核抖动，高负载仍可溢出 E 核。"),
                prof.pin_game_p_cores,
                true,
                c,
                ctx.callback(|on| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::PinGamePCores(on),
                    ))
                }),
            ),
            setting_combo_row_keyed(
                format!("prof-bgthr-{}", prof.id),
                "\u{E7B8}",
                "后台与系统进程限流（EcoQoS + 低 I/O + E 核）",
                Some("对搜索索引/更新/遥测等高噪进程启用效能模式、降 CPU/内存/磁盘 I/O 优先级并软绑能效核；自动跳过音频/语音/反作弊，退出还原。"),
                bg_throttle_tier_options(),
                Some(usize::from(prof.bg_throttle_tier.min(2))),
                c,
                ctx.callback(|idx| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::BgThrottleTier(idx),
                    ))
                }),
            ),
            setting_toggle_row(
                "\u{E916}",
                "启用 0.5 ms 高精度系统计时器",
                Some("游戏运行期间提升系统定时精度，减少帧率限制器与引擎定时抖动；退出立即释放。"),
                prof.high_res_timer,
                true,
                c,
                ctx.callback(|on| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::HighResTimer(on),
                    ))
                }),
            ),
            setting_combo_row_keyed(
                format!("prof-memtier-{}", prof.id),
                "\u{E74D}",
                "进入游戏自动内存清理",
                Some("启动时立即清理并在 OSD 显示释放内存量；自动跳过当前游戏与系统核心进程。"),
                memory_trim_tier_options(),
                Some(usize::from(prof.effective_memory_trim_tier())),
                c,
                ctx.callback(|idx| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::MemoryTrimTier(idx),
                    ))
                }),
            ),
            setting_toggle_row(
                "\u{E9D2}",
                "游玩期间备用内存防卡顿守护（类 ISLC）",
                Some("游戏运行期间每 30 秒低开销检测可用内存，低于 2 GB 时自动轻量清理低优先级备用列表，防止 3A 长玩掉帧。"),
                prof.auto_standby_guard,
                true,
                c,
                ctx.callback(|on| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::AutoStandbyGuard(on),
                    ))
                }),
            ),
        ];
        out.push(section_title("系统低延迟 · 进程限流与内存"));
        out.push(grouped_card_with_dividers(sys_rows, c));

        // ---- Card 3: Anti-Distraction ----
        let ux_rows = vec![
            setting_toggle_row(
                "\u{E8C1}",
                "进入游戏自动切换英文输入法",
                Some("自动关闭中文输入法候选态（含切屏返回游戏时），避免 WASD 误触发中文打字框。"),
                prof.force_english_ime,
                true,
                c,
                ctx.callback(|on| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::ForceEnglishIme(on),
                    ))
                }),
            ),
            setting_toggle_row(
                "\u{E7ED}",
                "游戏期间屏蔽桌面通知弹窗（免打扰）",
                Some("临时关闭 Windows Toast 弹窗，防止通知破坏 MPO 渲染通道造成瞬时掉帧或误触；退出自动恢复。"),
                prof.suppress_notifications,
                true,
                c,
                ctx.callback(|on| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::SuppressNotifications(on),
                    ))
                }),
            ),
            setting_toggle_row(
                "\u{E708}",
                "游戏期间防息屏 / 防休眠",
                Some("手柄或方向盘游玩长时间不碰键鼠时防止屏幕自动变暗或休眠，退出自动恢复。"),
                prof.keep_awake,
                true,
                c,
                ctx.callback(|on| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::KeepAwake(on),
                    ))
                }),
            ),
            setting_toggle_row(
                "\u{E72E}",
                "游戏期间自动锁定 Win 键",
                Some("仅在游戏处于前台全屏时拦截误触 Win 键，切出游戏或退出后立即恢复。"),
                prof.lock_win_key,
                true,
                c,
                ctx.callback(|on| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::LockWinKey(on),
                    ))
                }),
            ),
            setting_combo_row_keyed(
                format!("prof-xbox-{}", prof.id),
                "\u{E722}",
                "Xbox 快速截屏与 Game Bar 按需拉起",
                Some("进游戏时自动开启快速截屏（Win+Alt+PrtSc / Game Bar）并拉起 BcastDVR 服务，始终关闭后台回放录屏；退出游戏自动关闭并退出覆盖层进程，不停止 Xbox 登录与基础服务。"),
                xbox_on_demand_options(),
                Some(usize::from(prof.xbox_on_demand_mode.min(2))),
                c,
                ctx.callback(|idx| {
                    MainMsg::GameMode(GameModeMsg::EditSelectedProfile(
                        ProfileFieldEdit::XboxOnDemandMode(idx),
                    ))
                }),
            ),
            {
                let hib_mode = prof.xbox_on_demand_mode.max(1);
                let busy = self.xbox_busy;
                let status_text = format_xbox_status_line(&self.xbox_status);
                Border::new()
                    .padding(Thickness::new(18.0, 11.0, 18.0, 11.0))
                    .content(
                        Grid::new()
                            .columns([GridLength::Star(1.0), GridLength::Auto])
                            .column_spacing(12.0)
                            .children((
                                StackPanel::new()
                                    .orientation(Orientation::Horizontal)
                                    .spacing(12.0)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(0)
                                    .children((
                                        FontIcon::new()
                                            .glyph("\u{E7FC}")
                                            .font_size(16.0)
                                            .foreground(c.accent)
                                            .width(ICON_COL_W)
                                            .vertical_alignment(VerticalAlignment::Center),
                                        StackPanel::new()
                                            .spacing(2.0)
                                            .vertical_alignment(VerticalAlignment::Center)
                                            .children((
                                                TextBlock::new()
                                                    .text("本机 Xbox 快速截屏当前状态")
                                                    .font_size(14.0),
                                                TextBlock::new()
                                                    .text(status_text)
                                                    .font_size(12.0)
                                                    .foreground(c.secondary)
                                                    .text_wrapping(TextWrapping::Wrap),
                                            )),
                                    )),
                                StackPanel::new()
                                    .orientation(Orientation::Horizontal)
                                    .spacing(8.0)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(1)
                                    .children((
                                        hand_btn_wide(
                                            "立即拉起",
                                            false,
                                            !busy,
                                            82.0,
                                            ctx.message(MainMsg::GameMode(
                                                GameModeMsg::XboxQuickWake,
                                            )),
                                        ),
                                        hand_btn_wide(
                                            "立即休眠",
                                            false,
                                            !busy,
                                            82.0,
                                            ctx.message(MainMsg::GameMode(
                                                GameModeMsg::XboxQuickHibernate(hib_mode),
                                            )),
                                        ),
                                    )),
                            )),
                    )
                    .into()
            },
        ];
        out.push(section_title("游玩体验与防打扰"));
        out.push(grouped_card_with_dividers(ux_rows, c));
    }

    fn render_general_tab(
        &self,
        out: &mut Vec<View>,
        snap: &AppSnapshot,
        ctx: &mut ViewContext<MainWindow>,
        c: UiColors,
    ) {
        let ap = &snap.app_profiles;
        let cfg = &ap.config;

        let def_prof_idx = ap
            .profiles
            .iter()
            .position(|p| p.id == cfg.default_profile_id)
            .unwrap_or(0);
        let def_prof_sub = ap
            .profiles
            .get(def_prof_idx)
            .map(|p| format!("当前包含：{}", p.summary_line()))
            .unwrap_or_else(|| "在「方案管理」页签中自定义各方案的详细优化项。".into());
        let grace_sel = GRACE_CHOICES
            .iter()
            .position(|&s| s == cfg.exit_grace_secs)
            .or(Some(2));

        let mut strategy_rows = vec![
            setting_toggle_row(
                "\u{E7FC}",
                "自动进入游戏模式",
                Some("基于窗口事件零轮询触发，检测到全屏游戏时自动按方案优化性能并拉起监控。"),
                ap.enabled,
                true,
                c,
                ctx.callback(|on| MainMsg::GameMode(GameModeMsg::ToggleEnabled(on))),
            ),
            setting_toggle_row(
                "\u{E740}",
                "窗口全屏 / 无边框后再拉起监控悬浮窗",
                Some("进程拉起时立即执行性能优化与 OSD 提示；监控悬浮窗与帧率采集等待窗口进入全屏或无边框后再启动。关闭后窗口化游戏也会直接显示。"),
                cfg.wait_fullscreen_for_hud,
                ap.enabled,
                c,
                ctx.callback(|on| MainMsg::GameMode(GameModeMsg::ToggleWaitFullscreen(on))),
            ),
            setting_toggle_row(
                "\u{E71D}",
                "自动识别无边框 / 全屏游戏加入白名单",
                Some("自动纳管未记录的全屏程序（已过滤系统壳层及常见浏览器/播放器），随时可在下方拉黑。"),
                cfg.auto_fullscreen_detect,
                ap.enabled,
                c,
                ctx.callback(|on| MainMsg::GameMode(GameModeMsg::ToggleAutoFullscreen(on))),
            ),
            setting_combo_row_keyed(
                format!("def-prof-{}", ap.profiles.len()),
                "\u{E9E9}",
                "默认优化方案",
                Some(&def_prof_sub),
                ap.profiles.iter().map(|p| p.name.clone()).collect(),
                Some(def_prof_idx),
                c,
                ctx.callback(|idx| MainMsg::GameMode(GameModeMsg::SetDefaultProfile(idx))),
            ),
        ];

        // Collapsible advanced behavior row keeps the main card clean and concise.
        strategy_rows.push(
            Border::new()
                .padding(Thickness::new(14.0, 9.0, 18.0, 9.0))
                .content(
                    Grid::new()
                        .columns([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(8.0)
                        .children((
                            order_icon_btn(
                                if self.advanced_behavior_open {
                                    "\u{E70D}"
                                } else {
                                    "\u{E76C}"
                                },
                                true,
                                ctx.message(MainMsg::GameMode(GameModeMsg::ToggleAdvancedBehavior)),
                            ),
                            Border::new()
                                .grid_column(1)
                                .vertical_alignment(VerticalAlignment::Center)
                                .pointer_cursor(InputSystemCursorShape::Hand)
                                .content(
                                    Button::new()
                                        .style(ButtonStyle::Subtle)
                                        .horizontal_alignment(HorizontalAlignment::Stretch)
                                        .horizontal_content_alignment(HorizontalAlignment::Left)
                                        .padding(Thickness::new(4.0, 4.0, 4.0, 4.0))
                                        .on_click(ctx.message(MainMsg::GameMode(
                                            GameModeMsg::ToggleAdvancedBehavior,
                                        )))
                                        .content(
                                            TextBlock::new()
                                                .text("更多行为设置（保持显示 · ETW · 快捷键 · 宽限期）")
                                                .font_size(13.0)
                                                .foreground(c.secondary),
                                        ),
                                ),
                            Border::new()
                                .grid_column(2)
                                .vertical_alignment(VerticalAlignment::Center)
                                .content(
                                    TextBlock::new()
                                        .text(if self.advanced_behavior_open { "收起" } else { "展开" })
                                        .font_size(12.0)
                                        .foreground(c.tertiary),
                                ),
                        )),
                )
                .into(),
        );
        if self.advanced_behavior_open {
            strategy_rows.extend([
                setting_toggle_row(
                    "\u{E718}",
                    "游戏运行期间保持显示",
                    Some("切出焦点或操作其他窗口时不隐藏状态条与采样，直到白名单游戏退出。"),
                    cfg.keep_hud_while_running,
                    cfg.hud_enabled,
                    c,
                    ctx.callback(|on| MainMsg::GameMode(GameModeMsg::ToggleKeepHud(on))),
                ),
                setting_toggle_row(
                    "\u{E7FC}",
                    "启动游戏时显示 OSD 弹窗",
                    Some("检测到游戏进入并激活游戏模式时，在屏幕上方短暂弹出毛玻璃提示。"),
                    cfg.launch_osd_enabled,
                    true,
                    c,
                    ctx.callback(|on| MainMsg::GameMode(GameModeMsg::ToggleLaunchOsd(on))),
                ),
                setting_toggle_row(
                    "\u{E9D9}",
                    "启用无注入 ETW 帧率采集",
                    Some("仅在游戏激活时订阅系统呈现事件，不向游戏注入 DLL。"),
                    cfg.etw_enabled,
                    true,
                    c,
                    ctx.callback(|on| MainMsg::GameMode(GameModeMsg::ToggleGlobalEtw(on))),
                ),
                setting_toggle_row(
                    "\u{E765}",
                    "快捷键 Ctrl + Shift + O 显隐顶部条",
                    Some("游戏内无需切屏即可临时隐藏或恢复监控条。"),
                    cfg.hud_hotkey_enabled,
                    true,
                    c,
                    ctx.callback(|on| MainMsg::GameMode(GameModeMsg::ToggleHotkey(on))),
                ),
                setting_combo_row(
                    "\u{E916}",
                    "切屏恢复宽限期",
                    Some("未开启「保持显示」时，离开游戏窗口后等待恢复原模式的延迟。"),
                    vec![
                        "立即 (0 秒)".into(),
                        "2 秒".into(),
                        "4 秒（推荐）".into(),
                        "8 秒".into(),
                        "15 秒".into(),
                    ],
                    grace_sel,
                    c,
                    ctx.callback(|idx| MainMsg::GameMode(GameModeMsg::SetGracePeriod(idx))),
                ),
            ]);
        }
        out.push(section_title("触发与性能策略"));
        out.push(grouped_card_with_dividers(strategy_rows, c));

        // ---- Unified Process List (HUD-Shown History + Whitelist/Blacklist Rules) ----
        self.refresh_unified_cache(&ap.rules);
        let unified_cache = self.unified_cache.borrow();

        let mut list_rows: Vec<View> = Vec::new();
        list_rows.push(
            Border::new()
                .padding(Thickness::new(18.0, 11.0, 18.0, 11.0))
                .content(
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(12.0)
                        .children((
                            TextBlock::new()
                                .text(format!(
                                    "仅记录曾显示悬浮框及手动纳管的进程（共 {} 项）；左侧一键开关，右侧手动选策略。",
                                    unified_cache.rows.len()
                                ))
                                .font_size(12.5)
                                .foreground(c.secondary)
                                .text_wrapping(TextWrapping::Wrap)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(0),
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(8.0)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(1)
                                .children((
                                    Border::new()
                                        .pointer_cursor(InputSystemCursorShape::Hand)
                                        .vertical_alignment(VerticalAlignment::Center)
                                        .content(
                                            ToggleSwitch::new()
                                                .is_on(cfg.record_history)
                                                .on_content("记录中")
                                                .off_content("停记")
                                                .min_width(0.0)
                                                .on_toggled(ctx.callback(|on| {
                                                    MainMsg::GameMode(
                                                        GameModeMsg::ToggleRecordHistory(on),
                                                    )
                                                })),
                                        ),
                                    hand_btn_wide(
                                        if self.running_expanded {
                                            "收起窗口"
                                        } else {
                                            "从运行窗口添加"
                                        },
                                        self.running_expanded,
                                        true,
                                        106.0,
                                        ctx.message(MainMsg::GameMode(
                                            GameModeMsg::ToggleRunningExpanded,
                                        )),
                                    ),
                                    hand_btn_wide(
                                        "清空历史",
                                        false,
                                        !self.history.is_empty(),
                                        76.0,
                                        ctx.message(MainMsg::GameMode(GameModeMsg::ClearHistory)),
                                    ),
                                )),
                        )),
                )
                .into(),
        );

        if self.running_expanded {
            if self.running.is_empty() {
                list_rows.push(info_row(
                    Some("\u{E737}"),
                    "暂未枚举到其他可见窗口",
                    Some("点击顶部「刷新」重新扫描运行中的程序。"),
                    None,
                    c,
                ));
            } else {
                for proc in self.running.iter().take(10) {
                    let existing = app_profiles::find_matching_rule(&ap.rules, &proc.exe_name);
                    let badge = existing
                        .map(|r| format!(" · [{}]", r.policy.label()))
                        .unwrap_or_default();
                    let sub = format!("运行中 · PID {} · {}{}", proc.pid, proc.title, badge);
                    let exe_game = proc.exe_name.clone();
                    let title_game = Some(proc.title.clone());
                    let exe_hud = proc.exe_name.clone();
                    let title_hud = Some(proc.title.clone());
                    let exe_ign = proc.exe_name.clone();
                    list_rows.push(
                        Border::new()
                            .padding(Thickness::new(24.0, 8.0, 18.0, 8.0))
                            .content(
                                Grid::new()
                                    .columns([GridLength::Star(1.0), GridLength::Auto])
                                    .column_spacing(12.0)
                                    .children((
                                        StackPanel::new()
                                            .spacing(1.0)
                                            .vertical_alignment(VerticalAlignment::Center)
                                            .grid_column(0)
                                            .children((
                                                TextBlock::new()
                                                    .text(proc.exe_name.clone())
                                                    .font_size(13.0)
                                                    .font_weight(FontWeight::SEMI_BOLD),
                                                TextBlock::new()
                                                    .text(sub)
                                                    .font_size(11.5)
                                                    .foreground(c.secondary)
                                                    .text_wrapping(TextWrapping::Wrap),
                                            )),
                                        StackPanel::new()
                                            .orientation(Orientation::Horizontal)
                                            .spacing(6.0)
                                            .vertical_alignment(VerticalAlignment::Center)
                                            .grid_column(1)
                                            .children((
                                                hand_btn_wide(
                                                    "白名单",
                                                    existing.is_none(),
                                                    true,
                                                    62.0,
                                                    ctx.message(MainMsg::GameMode(
                                                        GameModeMsg::QuickAdd {
                                                            exe_name: exe_game,
                                                            title: title_game,
                                                            policy: ProcessPolicy::Game,
                                                        },
                                                    )),
                                                ),
                                                hand_btn_wide(
                                                    "仅监控",
                                                    false,
                                                    true,
                                                    60.0,
                                                    ctx.message(MainMsg::GameMode(
                                                        GameModeMsg::QuickAdd {
                                                            exe_name: exe_hud,
                                                            title: title_hud,
                                                            policy: ProcessPolicy::HudOnly,
                                                        },
                                                    )),
                                                ),
                                                hand_btn_wide(
                                                    "黑名单",
                                                    false,
                                                    true,
                                                    60.0,
                                                    ctx.message(MainMsg::GameMode(
                                                        GameModeMsg::QuickAdd {
                                                            exe_name: exe_ign,
                                                            title: None,
                                                            policy: ProcessPolicy::Ignore,
                                                        },
                                                    )),
                                                ),
                                            )),
                                    )),
                            )
                            .into(),
                    );
                }
            }
        }

        if unified_cache.rows.is_empty() {
            list_rows.push(info_row(
                Some("\u{E946}"),
                "暂无纳管进程",
                Some("开启自动识别后进入无边框/全屏游戏会自动记录于此，也可点击「添加 .exe…」或「从运行窗口添加」。"),
                None,
                c,
            ));
        } else {
            for idx in &unified_cache.rows {
                let rule = idx.rule_idx.and_then(|i| ap.rules.get(i));
                let hist = idx.hist_idx.and_then(|i| self.history.get(i));
                let Some(exe_name) = rule
                    .map(|r| r.exe_name.clone())
                    .or_else(|| hist.map(|h| h.exe_name.clone()))
                else {
                    continue;
                };
                let row = UnifiedProcessRow {
                    exe_name,
                    rule,
                    hist,
                };
                list_rows.push(render_unified_process_row(&row, snap, ctx, c));
            }
        }
        drop(unified_cache);
        out.push(section_title("进程与黑白名单"));
        out.push(grouped_card_with_dividers(list_rows, c));

        // ---- Optional Collapsible Recent Sessions ----
        if !self.sessions.is_empty() {
            let mut ses_rows: Vec<View> = vec![Border::new()
                .padding(Thickness::new(14.0, 9.0, 18.0, 9.0))
                .content(
                    Grid::new()
                        .columns([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(8.0)
                        .children((
                            order_icon_btn(
                                if self.sessions_expanded {
                                    "\u{E70D}"
                                } else {
                                    "\u{E76C}"
                                },
                                true,
                                ctx.message(MainMsg::GameMode(
                                    GameModeMsg::ToggleSessionsExpanded,
                                )),
                            ),
                            Border::new()
                                .grid_column(1)
                                .vertical_alignment(VerticalAlignment::Center)
                                .pointer_cursor(InputSystemCursorShape::Hand)
                                .content(
                                    Button::new()
                                        .style(ButtonStyle::Subtle)
                                        .horizontal_alignment(HorizontalAlignment::Stretch)
                                        .horizontal_content_alignment(HorizontalAlignment::Left)
                                        .padding(Thickness::new(4.0, 4.0, 4.0, 4.0))
                                        .on_click(ctx.message(MainMsg::GameMode(
                                            GameModeMsg::ToggleSessionsExpanded,
                                        )))
                                        .content(
                                            TextBlock::new()
                                                .text(format!(
                                                    "最近触发会话记录（{} 次）",
                                                    self.sessions.len()
                                                ))
                                                .font_size(13.0)
                                                .foreground(c.secondary),
                                        ),
                                ),
                            Border::new()
                                .grid_column(2)
                                .vertical_alignment(VerticalAlignment::Center)
                                .content(hand_btn_wide(
                                    "清空",
                                    false,
                                    true,
                                    56.0,
                                    ctx.message(MainMsg::GameMode(GameModeMsg::ClearSessions)),
                                )),
                        )),
                )
                .into()];
            if self.sessions_expanded {
                for srec in self.sessions.iter().take(10) {
                    let mode_str = mode_display(srec.applied_mode.as_deref(), srec.applied_gear);
                    let etw_str = if srec.etw_active { "ETW 已开" } else { "ETW 关闭" };
                    let note_str = srec
                        .note
                        .as_deref()
                        .map(|n| format!(" · {n}"))
                        .unwrap_or_default();
                    let sub = format!(
                        "{} · {mode_str} · {etw_str} · {} · 时长 {}{note_str}",
                        srec.policy.label(),
                        format_timestamp_ms(srec.started_ms),
                        format_duration(srec.duration_secs)
                    );
                    ses_rows.push(info_row(
                        Some("\u{E81C}"),
                        &srec.exe_name,
                        Some(&sub),
                        None,
                        c,
                    ));
                }
            }
            out.push(grouped_card_with_dividers(ses_rows, c));
        }
    }

    fn render_appearance_tab(
        &self,
        out: &mut Vec<View>,
        snap: &AppSnapshot,
        ctx: &mut ViewContext<MainWindow>,
        c: UiColors,
    ) {
        let cfg = &snap.app_profiles.config;
        let style = cfg.hud_style;
        let norm_pos = style.normalize_position(cfg.hud_position);
        let supported_pos = style.supported_positions();
        let pos_sel = supported_pos.iter().position(|&p| p == norm_pos).or(Some(0));
        let min_opacity = if style == HudStyle::TopStrip { 0 } else { 15 };
        let opacity_val = cfg.hud_opacity_pct.clamp(min_opacity, 100);
        let font_size_val = cfg.hud_font_size.clamp(10, 18);
        let norm_refresh = app_profiles::normalize_hud_refresh_ms(cfg.hud_refresh_ms);
        let refresh_sel = HUD_REFRESH_OPTIONS
            .iter()
            .position(|&(ms, _)| ms == norm_refresh)
            .or(Some(2));
        let font_sel = HUD_FONT_OPTIONS
            .iter()
            .position(|&(fam, _)| fam.eq_ignore_ascii_case(&cfg.hud_font_family))
            .or(Some(0));

        let mut look_rows = vec![
            setting_toggle_row(
                "\u{E7F4}",
                "显示游戏性能悬浮窗",
                Some("点击穿透、纯软件 Direct2D 绘制，无 DLL 注入。"),
                cfg.hud_enabled,
                true,
                c,
                ctx.callback(|on| MainMsg::GameMode(GameModeMsg::ToggleGlobalHud(on))),
            ),
            setting_combo_row(
                "\u{E8A1}",
                "悬浮窗样式",
                Some(style.description()),
                HudStyle::ALL.iter().map(|s| s.label().to_string()).collect(),
                Some(style.to_index()),
                c,
                ctx.callback(|idx| MainMsg::GameMode(GameModeMsg::SetHudStyle(idx))),
            ),
            setting_combo_row_keyed(
                format!("hud-pos-{style:?}"),
                "\u{E8A7}",
                if style == HudStyle::TopStrip {
                    "通栏内容对齐"
                } else {
                    "停靠位置"
                },
                None,
                supported_pos
                    .iter()
                    .map(|&p| style.position_label(p).to_string())
                    .collect(),
                pos_sel,
                c,
                ctx.callback(|idx| MainMsg::GameMode(GameModeMsg::SetHudPosition(idx))),
            ),
        ];

        let has_x = style.supports_offset_x(norm_pos);
        let has_y = style.supports_offset_y(norm_pos);
        if has_x {
            let dx = cfg.hud_offset_x.clamp(-300, 300);
            let lbl = if dx == 0 {
                "默认".to_string()
            } else if dx > 0 {
                format!("+{dx}px")
            } else {
                format!("{dx}px")
            };
            look_rows.push(setting_slider_row(
                "\u{E76F}",
                "水平位置微调 (X)",
                Some("基于当前停靠方位向左（负值）或向右（正值）微调，自动限制在屏幕内。"),
                f64::from(dx),
                -300.0,
                300.0,
                5.0,
                lbl,
                c,
                ctx.callback(|v: f64| {
                    let dx = if v.is_finite() {
                        v.round().clamp(-300.0, 300.0) as i16
                    } else {
                        0
                    };
                    MainMsg::GameMode(GameModeMsg::SetHudOffsetX(dx))
                }),
            ));
        }
        if has_y {
            let dy = cfg.hud_offset_y.clamp(-200, 200);
            let lbl = if dy == 0 {
                "默认".to_string()
            } else if dy > 0 {
                format!("+{dy}px")
            } else {
                format!("{dy}px")
            };
            look_rows.push(setting_slider_row(
                "\u{E74A}",
                "垂直位置微调 (Y)",
                Some("基于当前停靠方位向上（负值）或向下（正值）微调，自动限制在屏幕内。"),
                f64::from(dy),
                -200.0,
                200.0,
                5.0,
                lbl,
                c,
                ctx.callback(|v: f64| {
                    let dy = if v.is_finite() {
                        v.round().clamp(-200.0, 200.0) as i16
                    } else {
                        0
                    };
                    MainMsg::GameMode(GameModeMsg::SetHudOffsetY(dy))
                }),
            ));
        }
        if (has_x || has_y) && (cfg.hud_offset_x != 0 || cfg.hud_offset_y != 0) {
            look_rows.push(
                Border::new()
                    .padding(Thickness::new(18.0, 9.0, 18.0, 9.0))
                    .content(
                        Grid::new()
                            .columns([GridLength::Star(1.0), GridLength::Auto])
                            .column_spacing(12.0)
                            .children((
                                TextBlock::new()
                                    .text(format!(
                                        "当前偏移：X {} px，Y {} px",
                                        cfg.hud_offset_x, cfg.hud_offset_y
                                    ))
                                    .font_size(12.0)
                                    .foreground(c.secondary)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(0),
                                Border::new()
                                    .grid_column(1)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .content(hand_btn_wide(
                                        "复位偏移",
                                        false,
                                        true,
                                        80.0,
                                        ctx.message(MainMsg::GameMode(GameModeMsg::ResetHudOffset)),
                                    )),
                            )),
                    )
                    .into(),
            );
        }

        let opacity_min = f64::from(min_opacity);
        look_rows.push(setting_slider_row(
            "\u{E790}",
            match style {
                HudStyle::TopStrip => "背景模糊阴影浓度",
                HudStyle::MinimalText => "文字整体不透明度",
                _ => "背景不透明度",
            },
            Some(match style {
                HudStyle::TopStrip => {
                    "调节监控栏背后边缘模糊阴影的深浅（0% 为纯透明无阴影，推荐 65%–75%）。"
                }
                HudStyle::MinimalText => "无框模式不绘制背景框，滑块控制纯文字与阴影的整体透明度。",
                _ => "15%–100% 自由调节，拖动时悬浮窗实时更新。",
            }),
            f64::from(opacity_val),
            opacity_min,
            100.0,
            1.0,
            format!("{opacity_val}%"),
            c,
            ctx.callback(move |v: f64| {
                let pct = if v.is_finite() {
                    v.round().clamp(opacity_min, 100.0) as u8
                } else {
                    72
                };
                MainMsg::GameMode(GameModeMsg::SetHudOpacity(pct))
            }),
        ));

        look_rows.extend([
            setting_toggle_row(
                "\u{E737}",
                "窗口内客户区吸附与层级跟随（无注入）",
                Some("将监控条紧贴游戏窗口内部画面区域并跟随窗口移动、缩放及 Z 序层级，窗口化游戏也能在窗口内看到且零反作弊风险。"),
                cfg.hud_anchor_game_window,
                true,
                c,
                ctx.callback(|on| MainMsg::GameMode(GameModeMsg::ToggleHudAnchorWindow(on))),
            ),
            setting_toggle_row(
                "\u{E790}",
                "彩色分区标题（游戏加加配色）",
                Some("开启后按 FPS 绿、CPU 蓝、GPU 橙、显存珊瑚、内存薄荷着色；关闭后为纯白中性风格。"),
                cfg.hud_colored_labels,
                true,
                c,
                ctx.callback(|on| MainMsg::GameMode(GameModeMsg::ToggleColoredLabels(on))),
            ),
            setting_combo_row(
                "\u{E8D2}",
                "监控条字体",
                Some("基于 DirectWrite 真实字形动态测宽并启用等宽数字，切换任意字体与字号均不重叠遮盖。"),
                HUD_FONT_OPTIONS
                    .iter()
                    .map(|&(_, label)| label.to_string())
                    .collect(),
                font_sel,
                c,
                ctx.callback(|idx| MainMsg::GameMode(GameModeMsg::SetHudFontFamily(idx))),
            ),
            setting_slider_row(
                "\u{E8E9}",
                "监控条字号",
                Some("10–18 px 调节，行高、槽位与圆角按真实字形同步适配。"),
                f64::from(font_size_val),
                10.0,
                18.0,
                1.0,
                format!("{font_size_val} px"),
                c,
                ctx.callback(|v: f64| {
                    let sz = if v.is_finite() {
                        v.round().clamp(10.0, 18.0) as u8
                    } else {
                        12
                    };
                    MainMsg::GameMode(GameModeMsg::SetHudFontSize(sz))
                }),
            ),
            setting_combo_row(
                "\u{E9D2}",
                "硬件采样频率",
                Some("独立于过渡动画；默认 1000 ms（1 秒）兼顾低开销与准确度。"),
                HUD_REFRESH_OPTIONS
                    .iter()
                    .map(|&(_, label)| label.to_string())
                    .collect(),
                refresh_sel,
                c,
                ctx.callback(|idx| MainMsg::GameMode(GameModeMsg::SetHudRefresh(idx))),
            ),
            setting_toggle_row(
                "\u{E777}",
                "减弱动态效果",
                Some("关闭时所有采样频率均启用平滑数字过渡与渐显动效；开启后改为静态直接刷新。"),
                cfg.hud_reduce_motion,
                true,
                c,
                ctx.callback(|on| MainMsg::GameMode(GameModeMsg::ToggleReduceMotion(on))),
            ),
        ]);
        out.push(section_title("样式 · 位置 · 字体与动效"));
        out.push(grouped_card_with_dividers(look_rows, c));

        let mut sensor_rows = vec![
            setting_combo_row(
                "\u{E9CA}",
                "CPU 温度来源",
                None,
                vec![
                    "EC 区域 0x00（默认）".into(),
                    "系统 ACPI 热区（TZ00）".into(),
                    "不显示温度".into(),
                ],
                Some(cfg.cpu_temp_source.to_index()),
                c,
                ctx.callback(|idx| MainMsg::GameMode(GameModeMsg::SetCpuTempSource(idx))),
            ),
            setting_combo_row(
                "\u{E945}",
                "CPU 功耗来源（RAPL）",
                None,
                vec![
                    "封装功耗 (PKG · 默认)".into(),
                    "核心功耗 (PP0)".into(),
                    "不显示功耗".into(),
                ],
                Some(cfg.cpu_power_source.to_index()),
                c,
                ctx.callback(|idx| MainMsg::GameMode(GameModeMsg::SetCpuPowerSource(idx))),
            ),
            setting_combo_row(
                "\u{E9D9}",
                "帧率低帧报警策略",
                Some("按阈值分段着色：达到预警阈值显示绿色，低于预警阈值显示琥珀色，低于严重掉帧阈值显示红色；平均 FPS 与 Low 1% 共用阈值。"),
                vec![
                    "关闭（保持默认配色）".into(),
                    "仅监控平均 FPS".into(),
                    "平均 FPS + Low 1% 同时预警".into(),
                ],
                Some(cfg.fps_warn_policy.to_index()),
                c,
                ctx.callback(|idx| MainMsg::GameMode(GameModeMsg::SetFpsWarnPolicy(idx))),
            ),
        ];
        if cfg.fps_warn_policy != FpsWarnPolicy::Off {
            let warn_fps = cfg.fps_warn_fps.clamp(20, 240);
            let crit_max = warn_fps.saturating_sub(5).max(10);
            let crit_fps = cfg.fps_crit_fps.clamp(10, crit_max);
            sensor_rows.push(setting_slider_row(
                "\u{E7BA}",
                "帧率预警阈值（琥珀）",
                Some("低于该帧率时显示琥珀色提醒，达到或高于该阈值时显示绿色。"),
                f64::from(warn_fps),
                20.0,
                240.0,
                5.0,
                format!("<{warn_fps}"),
                c,
                ctx.callback(|v: f64| {
                    let fps = if v.is_finite() {
                        v.round().clamp(20.0, 240.0) as u32
                    } else {
                        60
                    };
                    MainMsg::GameMode(GameModeMsg::SetFpsWarnFps(fps))
                }),
            ));
            sensor_rows.push(setting_slider_row(
                "\u{EA39}",
                "严重掉帧阈值（红色）",
                Some("低于该帧率时显示红色告警（自动低于预警阈值）。"),
                f64::from(crit_fps),
                10.0,
                f64::from(crit_max.max(15)),
                5.0,
                format!("<{crit_fps}"),
                c,
                ctx.callback(|v: f64| {
                    let fps = if v.is_finite() {
                        v.round().clamp(10.0, 235.0) as u32
                    } else {
                        30
                    };
                    MainMsg::GameMode(GameModeMsg::SetFpsCritFps(fps))
                }),
            ));
        }

        sensor_rows.push(setting_toggle_row(
            "\u{E7BA}",
            "温度变色警告",
            Some("默认保持纯白数字；开启后可在下方自由设定预警与高温变色阈值。"),
            cfg.temp_warn_enabled,
            true,
            c,
            ctx.callback(|on| MainMsg::GameMode(GameModeMsg::ToggleTempWarn(on))),
        ));
        if cfg.temp_warn_enabled {
            let warn_c = cfg.temp_warn_c.clamp(60, 105);
            let hot_min = warn_c.saturating_add(5).min(115);
            let hot_c = cfg.temp_hot_c.clamp(hot_min, 115);
            sensor_rows.push(setting_slider_row(
                "\u{E9CE}",
                "高温预警阈值（琥珀）",
                None,
                f64::from(warn_c),
                60.0,
                105.0,
                1.0,
                format!("{warn_c}°C"),
                c,
                ctx.callback(|v: f64| {
                    let t = if v.is_finite() {
                        v.round().clamp(60.0, 105.0) as u32
                    } else {
                        85
                    };
                    MainMsg::GameMode(GameModeMsg::SetTempWarnC(t))
                }),
            ));
            sensor_rows.push(setting_slider_row(
                "\u{E9CA}",
                "过热报警阈值（红色）",
                None,
                f64::from(hot_c),
                f64::from(hot_min),
                115.0,
                1.0,
                format!("{hot_c}°C"),
                c,
                ctx.callback(|v: f64| {
                    let t = if v.is_finite() {
                        v.round().clamp(65.0, 115.0) as u32
                    } else {
                        95
                    };
                    MainMsg::GameMode(GameModeMsg::SetTempHotC(t))
                }),
            ));
        }
        out.push(section_title("传感器与告警策略"));
        out.push(grouped_card_with_dividers(sensor_rows, c));
    }

    fn render_layout_tab(
        &self,
        out: &mut Vec<View>,
        snap: &AppSnapshot,
        ctx: &mut ViewContext<MainWindow>,
        c: UiColors,
    ) {
        let cfg = &snap.app_profiles.config;
        let sections = cfg.normalized_hud_layout();
        let sec_count = sections.len();
        let all_expanded = self.expanded_sections.len() >= sec_count;

        let mut layout_rows: Vec<View> = Vec::new();
        layout_rows.push(
            Border::new()
                .padding(Thickness::new(18.0, 11.0, 18.0, 11.0))
                .content(
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(12.0)
                        .children((
                            TextBlock::new()
                                .text("GPU 与显存为独立分区；点击分区可展开勾选具体指标并调整顺序。")
                                .font_size(12.5)
                                .foreground(c.secondary)
                                .text_wrapping(TextWrapping::Wrap)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(0),
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(6.0)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(1)
                                .children((
                                    hand_btn_wide(
                                        if all_expanded { "全部收起" } else { "全部展开" },
                                        false,
                                        true,
                                        76.0,
                                        ctx.message(MainMsg::GameMode(
                                            GameModeMsg::ToggleExpandAllSections,
                                        )),
                                    ),
                                    hand_btn_wide(
                                        "恢复默认",
                                        false,
                                        true,
                                        76.0,
                                        ctx.message(MainMsg::GameMode(
                                            GameModeMsg::ResetHudLayout,
                                        )),
                                    ),
                                )),
                        )),
                )
                .into(),
        );

        for (sidx, sec) in sections.iter().enumerate() {
            let expanded = self.expanded_sections.contains(&sec.id);
            let sec_id_exp = sec.id.clone();
            let sec_id_exp_lbl = sec.id.clone();
            let sec_id_tog = sec.id.clone();
            let sec_id_up = sec.id.clone();
            let sec_id_dn = sec.id.clone();
            let sec_label = app_profiles::hud_section_label(&sec.id);

            let active_names: Vec<&str> = sec
                .items
                .iter()
                .filter(|i| i.enabled)
                .map(|i| app_profiles::hud_item_label(&sec.id, &i.id))
                .collect();
            let sec_summary = if !sec.enabled {
                "分区已隐藏".to_string()
            } else if active_names.is_empty() {
                "未勾选显示项".to_string()
            } else {
                active_names.join(" · ")
            };

            let header_row = Grid::new()
                .columns([
                    GridLength::Auto,
                    GridLength::Auto,
                    GridLength::Star(1.0),
                    GridLength::Auto,
                ])
                .column_spacing(8.0)
                .children((
                    Border::new()
                        .grid_column(0)
                        .vertical_alignment(VerticalAlignment::Center)
                        .content(order_icon_btn(
                            if expanded { "\u{E70D}" } else { "\u{E76C}" },
                            true,
                            ctx.message(MainMsg::GameMode(GameModeMsg::ToggleSectionExpanded(
                                sec_id_exp,
                            ))),
                        )),
                    Border::new()
                        .grid_column(1)
                        .vertical_alignment(VerticalAlignment::Center)
                        .content(
                            CheckBox::new()
                                .min_width(0.0)
                                .width(22.0)
                                .is_checked(Some(sec.enabled))
                                .on_is_checked_changed(ctx.callback(move |val: Option<bool>| {
                                    MainMsg::GameMode(GameModeMsg::ToggleSection {
                                        id: sec_id_tog.clone(),
                                        on: val == Some(true),
                                    })
                                })),
                        ),
                    Border::new()
                        .grid_column(2)
                        .vertical_alignment(VerticalAlignment::Center)
                        .pointer_cursor(InputSystemCursorShape::Hand)
                        .content(
                            Button::new()
                                .style(ButtonStyle::Subtle)
                                .horizontal_alignment(HorizontalAlignment::Stretch)
                                .horizontal_content_alignment(HorizontalAlignment::Left)
                                .padding(Thickness::new(6.0, 4.0, 6.0, 4.0))
                                .on_click(ctx.message(MainMsg::GameMode(
                                    GameModeMsg::ToggleSectionExpanded(sec_id_exp_lbl),
                                )))
                                .content(
                                    StackPanel::new()
                                        .orientation(Orientation::Horizontal)
                                        .spacing(10.0)
                                        .vertical_alignment(VerticalAlignment::Center)
                                        .children((
                                            FontIcon::new()
                                                .glyph(section_glyph(&sec.id))
                                                .font_size(14.0)
                                                .foreground(if sec.enabled {
                                                    c.secondary
                                                } else {
                                                    c.tertiary
                                                })
                                                .vertical_alignment(VerticalAlignment::Center),
                                            TextBlock::new()
                                                .text(sec_label.to_string())
                                                .font_size(13.5)
                                                .font_weight(FontWeight::SEMI_BOLD)
                                                .vertical_alignment(VerticalAlignment::Center),
                                            TextBlock::new()
                                                .text(sec_summary)
                                                .font_size(12.0)
                                                .foreground(if sec.enabled {
                                                    c.secondary
                                                } else {
                                                    c.tertiary
                                                })
                                                .vertical_alignment(VerticalAlignment::Center),
                                        )),
                                ),
                        ),
                    StackPanel::new()
                        .orientation(Orientation::Horizontal)
                        .spacing(2.0)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(3)
                        .children((
                            order_icon_btn(
                                "\u{E74A}",
                                sidx > 0,
                                ctx.message(MainMsg::GameMode(GameModeMsg::MoveSection {
                                    id: sec_id_up,
                                    delta: -1,
                                })),
                            ),
                            order_icon_btn(
                                "\u{E74B}",
                                sidx + 1 < sec_count,
                                ctx.message(MainMsg::GameMode(GameModeMsg::MoveSection {
                                    id: sec_id_dn,
                                    delta: 1,
                                })),
                            ),
                        )),
                ));

            let mut sec_children: Vec<View> = vec![header_row.into()];
            if expanded {
                let mut sub_rows: Vec<KeyedView> = Vec::with_capacity(sec.items.len());
                let item_count = sec.items.len();
                for (iidx, it) in sec.items.iter().enumerate() {
                    let is_muted = !sec.enabled;
                    let s_tog = sec.id.clone();
                    let i_tog = it.id.clone();
                    let s_up = sec.id.clone();
                    let i_up = it.id.clone();
                    let s_dn = sec.id.clone();
                    let i_dn = it.id.clone();
                    let label = app_profiles::hud_item_label(&sec.id, &it.id);
                    let extra = match (sec.id.as_str(), it.id.as_str()) {
                        ("cpu", "temp") if cfg.cpu_temp_source == CpuTempSource::Off => {
                            "（温度源已关）"
                        }
                        ("cpu", "power") if cfg.cpu_power_source == CpuPowerSource::Off => {
                            "（功耗源已关）"
                        }
                        ("cpu", "volt") => {
                            if crate::hardware::gpu_load::is_pawnio_installed() {
                                "（实时 VID · PawnIO）"
                            } else {
                                "（需 PawnIO 与管理员权限）"
                            }
                        }
                        ("vram", "temp") => "（驱动支持时显示）",
                        _ => "",
                    };
                    let mut item_tb = TextBlock::new()
                        .text(format!("{label}{extra}"))
                        .font_size(12.5)
                        .vertical_alignment(VerticalAlignment::Center);
                    if is_muted {
                        item_tb = item_tb.foreground(c.tertiary);
                    }
                    let row_key = format!("hud-item-{}-{}", sec.id, it.id);
                    sub_rows.push(keyed(
                        row_key,
                        Border::new()
                            .padding(Thickness::new(10.0, 3.0, 6.0, 3.0))
                            .content(
                                Grid::new()
                                    .columns([GridLength::Star(1.0), GridLength::Auto])
                                    .column_spacing(8.0)
                                    .children((
                                        StackPanel::new()
                                            .orientation(Orientation::Horizontal)
                                            .spacing(8.0)
                                            .vertical_alignment(VerticalAlignment::Center)
                                            .grid_column(0)
                                            .children((
                                                CheckBox::new()
                                                    .min_width(0.0)
                                                    .width(22.0)
                                                    .is_enabled(!is_muted)
                                                    .is_checked(Some(it.enabled))
                                                    .on_is_checked_changed(ctx.callback(
                                                        move |val: Option<bool>| {
                                                            MainMsg::GameMode(
                                                                GameModeMsg::ToggleItem {
                                                                    section: s_tog.clone(),
                                                                    item: i_tog.clone(),
                                                                    on: val == Some(true),
                                                                },
                                                            )
                                                        },
                                                    )),
                                                item_tb,
                                            )),
                                        StackPanel::new()
                                            .orientation(Orientation::Horizontal)
                                            .spacing(2.0)
                                            .vertical_alignment(VerticalAlignment::Center)
                                            .grid_column(1)
                                            .children((
                                                order_icon_btn(
                                                    "\u{E74A}",
                                                    !is_muted && iidx > 0,
                                                    ctx.message(MainMsg::GameMode(
                                                        GameModeMsg::MoveItem {
                                                            section: s_up,
                                                            item: i_up,
                                                            delta: -1,
                                                        },
                                                    )),
                                                ),
                                                order_icon_btn(
                                                    "\u{E74B}",
                                                    !is_muted && iidx + 1 < item_count,
                                                    ctx.message(MainMsg::GameMode(
                                                        GameModeMsg::MoveItem {
                                                            section: s_dn,
                                                            item: i_dn,
                                                            delta: 1,
                                                        },
                                                    )),
                                                ),
                                            )),
                                    )),
                            ),
                    ));
                }
                sec_children.push(
                    Border::new()
                        .margin(Thickness::new(34.0, 6.0, 0.0, 2.0))
                        .padding(Thickness::new(4.0, 4.0, 4.0, 4.0))
                        .corner_radius(6.0)
                        .border_brush(c.divider)
                        .border_thickness(Thickness::uniform(1.0))
                        .content(StackPanel::new().spacing(2.0).keyed_children(sub_rows))
                        .into(),
                );
            }

            layout_rows.push(
                Border::new()
                    .padding(Thickness::new(14.0, 8.0, 18.0, 8.0))
                    .content(StackPanel::new().spacing(2.0).children(sec_children))
                    .into(),
            );
        }

        out.push(section_title("面板分区与排序"));
        out.push(grouped_card_with_dividers(layout_rows, c));
    }
}

fn render_unified_process_row(
    row: &UnifiedProcessRow<'_>,
    snap: &AppSnapshot,
    ctx: &mut ViewContext<MainWindow>,
    c: UiColors,
) -> View {
    let policy = row.rule.map(|r| r.policy).unwrap_or(ProcessPolicy::Ignore);
    let is_allowed = row
        .rule
        .is_some_and(|r| r.policy != ProcessPolicy::Ignore);
    let title_opt = row
        .rule
        .and_then(|r| r.display_name.clone())
        .or_else(|| row.hist.filter(|h| !h.last_title.is_empty()).map(|h| h.last_title.clone()));

    let mut sub_parts: Vec<String> = Vec::new();
    if let Some(ref t) = title_opt {
        sub_parts.push(t.clone());
    }
    if let Some(r) = row.rule {
        if r.policy.wants_perf() {
            let eff = app_profiles::resolve_rule_profile(
                r,
                &snap.app_profiles.config,
                &snap.app_profiles.profiles,
            );
            if r.profile_id.is_some() {
                sub_parts.push(format!("方案：{}", eff.name));
            } else {
                sub_parts.push(format!("默认方案（{}）", eff.name));
            }
        } else if r.policy == ProcessPolicy::Ignore {
            sub_parts.push("已拉黑（不触发）".into());
        }
        if r.auto_added {
            sub_parts.push("自动识别".into());
        }
    } else {
        sub_parts.push("未纳管".into());
    }
    if let Some(h) = row.hist {
        sub_parts.push(format!(
            "弹出 {} 次 · 累计 {} · {}",
            h.enter_count,
            format_duration(h.total_secs),
            format_timestamp_ms(h.last_seen_ms)
        ));
    }
    let sub = sub_parts.join(" · ");

    let exe_tog = row.exe_name.clone();
    let title_tog = title_opt.clone();
    let exe_prof = row.exe_name.clone();
    let exe_etw = row.exe_name.clone();
    let exe_pol = row.exe_name.clone();
    let title_pol = title_opt.clone();
    let exe_rm = row.exe_name.clone();

    // Controls ordered: [Optimization Scheme (left, with reserved "默认方案")] [ETW] [Strategy (right)] [🗑]
    let mut controls: Vec<View> = Vec::new();
    if let Some(r) = row.rule {
        if r.policy.wants_perf() {
            let mut prof_items = Vec::with_capacity(snap.app_profiles.profiles.len() + 1);
            prof_items.push("默认方案".to_string());
            for p in &snap.app_profiles.profiles {
                prof_items.push(p.name.clone());
            }
            let prof_sel = r
                .profile_id
                .as_deref()
                .and_then(|pid| snap.app_profiles.profiles.iter().position(|p| p.id == pid))
                .map(|idx| idx + 1)
                .unwrap_or(0);
            controls.push(
                Grid::new()
                    .vertical_alignment(VerticalAlignment::Center)
                    .keyed_children([keyed(
                        format!("rprof-{}-{}", row.exe_name, snap.app_profiles.profiles.len()),
                        ComboBox::new()
                            .width(136.0)
                            .items_source(prof_items)
                            .selected_index(Some(prof_sel))
                            .on_selection_changed(ctx.callback(move |idx| {
                                MainMsg::GameMode(GameModeMsg::SetRuleProfile {
                                    exe: exe_prof.clone(),
                                    idx,
                                })
                            })),
                    )])
                    .into(),
            );
        }
        if r.policy.wants_hud() {
            controls.push(hand_btn_wide(
                if r.etw_enabled { "ETW 开" } else { "ETW 关" },
                r.etw_enabled,
                snap.app_profiles.config.etw_enabled,
                62.0,
                ctx.message(MainMsg::GameMode(GameModeMsg::ToggleRuleEtw(exe_etw))),
            ));
        }
    }
    controls.push(
        ComboBox::new()
            .width(108.0)
            .items_source(policy_options())
            .selected_index(Some(policy.to_index()))
            .on_selection_changed(ctx.callback(move |idx| {
                MainMsg::GameMode(GameModeMsg::SetRulePolicy {
                    exe: exe_pol.clone(),
                    title: title_pol.clone(),
                    idx,
                })
            }))
            .into(),
    );
    controls.push(delete_icon_btn(
        ctx.message(MainMsg::GameMode(GameModeMsg::RemoveProcess(exe_rm))),
    ));

    Border::new()
        .padding(Thickness::new(18.0, 10.0, 18.0, 10.0))
        .content(
            Grid::new()
                .columns([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
                .column_spacing(12.0)
                .children((
                    Border::new()
                        .pointer_cursor(InputSystemCursorShape::Hand)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(0)
                        .content(
                            ToggleSwitch::new()
                                .is_on(is_allowed)
                                .on_content("")
                                .off_content("")
                                .min_width(0.0)
                                .on_toggled(ctx.callback(move |on| {
                                    MainMsg::GameMode(GameModeMsg::ToggleProcessAllowed {
                                        exe_name: exe_tog.clone(),
                                        title: title_tog.clone(),
                                        on,
                                    })
                                })),
                        ),
                    StackPanel::new()
                        .spacing(2.0)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(1)
                        .children((
                            TextBlock::new()
                                .text(row.exe_name.clone())
                                .font_size(14.0)
                                .font_weight(FontWeight::SEMI_BOLD),
                            TextBlock::new()
                                .text(sub)
                                .font_size(11.5)
                                .foreground(c.secondary)
                                .text_wrapping(TextWrapping::Wrap),
                        )),
                    StackPanel::new()
                        .orientation(Orientation::Horizontal)
                        .spacing(6.0)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(2)
                        .children(controls),
                )),
        )
        .into()
}

fn setting_left(glyph: &str, title: &str, subtitle: Option<&str>, c: UiColors) -> View {
    let text_col: View = if let Some(sub) = subtitle {
        StackPanel::new()
            .spacing(2.0)
            .vertical_alignment(VerticalAlignment::Center)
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
            ))
            .into()
    } else {
        TextBlock::new()
            .text(title.to_string())
            .font_size(14.0)
            .vertical_alignment(VerticalAlignment::Center)
            .into()
    };

    Grid::new()
        .columns([GridLength::Pixel(ICON_COL_W), GridLength::Star(1.0)])
        .column_spacing(14.0)
        .grid_column(0)
        .children((
            FontIcon::new()
                .glyph(glyph)
                .font_size(17.0)
                .foreground(c.secondary)
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(0),
            Border::new()
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(1)
                .content(text_col),
        ))
        .into()
}

fn setting_toggle_row(
    glyph: &str,
    title: &str,
    subtitle: Option<&str>,
    is_on: bool,
    enabled: bool,
    c: UiColors,
    on_toggled: Callback<bool>,
) -> View {
    Border::new()
        .padding(Thickness::new(18.0, 12.0, 18.0, 12.0))
        .content(
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto])
                .column_spacing(16.0)
                .children((
                    setting_left(glyph, title, subtitle, c),
                    Border::new()
                        .pointer_cursor(InputSystemCursorShape::Hand)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(1)
                        .content(
                            ToggleSwitch::new()
                                .is_on(is_on)
                                .is_enabled(enabled)
                                .on_content("")
                                .off_content("")
                                .min_width(0.0)
                                .on_toggled(on_toggled),
                        ),
                )),
        )
        .into()
}

#[allow(clippy::too_many_arguments)]
fn setting_combo_row_keyed(
    key: String,
    glyph: &str,
    title: &str,
    subtitle: Option<&str>,
    items: Vec<String>,
    selected: Option<usize>,
    c: UiColors,
    on_changed: Callback<Option<usize>>,
) -> View {
    Border::new()
        .padding(Thickness::new(18.0, 11.0, 18.0, 11.0))
        .content(
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto])
                .column_spacing(16.0)
                .children((
                    setting_left(glyph, title, subtitle, c),
                    Grid::new()
                        .grid_column(1)
                        .vertical_alignment(VerticalAlignment::Center)
                        .keyed_children([keyed(
                            key,
                            ComboBox::new()
                                .width(RIGHT_CTRL_W)
                                .horizontal_alignment(HorizontalAlignment::Right)
                                .vertical_alignment(VerticalAlignment::Center)
                                .items_source(items)
                                .selected_index(selected)
                                .on_selection_changed(on_changed),
                        )]),
                )),
        )
        .into()
}

fn setting_combo_row(
    glyph: &str,
    title: &str,
    subtitle: Option<&str>,
    items: Vec<String>,
    selected: Option<usize>,
    c: UiColors,
    on_changed: Callback<Option<usize>>,
) -> View {
    Border::new()
        .padding(Thickness::new(18.0, 11.0, 18.0, 11.0))
        .content(
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto])
                .column_spacing(16.0)
                .children((
                    setting_left(glyph, title, subtitle, c),
                    ComboBox::new()
                        .width(RIGHT_CTRL_W)
                        .horizontal_alignment(HorizontalAlignment::Right)
                        .vertical_alignment(VerticalAlignment::Center)
                        .items_source(items)
                        .selected_index(selected)
                        .on_selection_changed(on_changed)
                        .grid_column(1),
                )),
        )
        .into()
}

#[allow(clippy::too_many_arguments)]
fn setting_slider_row(
    glyph: &str,
    title: &str,
    subtitle: Option<&str>,
    value: f64,
    min: f64,
    max: f64,
    step: f64,
    value_label: String,
    c: UiColors,
    on_changed: Callback<f64>,
) -> View {
    Border::new()
        .padding(Thickness::new(18.0, 11.0, 18.0, 11.0))
        .content(
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto])
                .column_spacing(16.0)
                .children((
                    setting_left(glyph, title, subtitle, c),
                    StackPanel::new()
                        .orientation(Orientation::Horizontal)
                        .spacing(10.0)
                        .width(RIGHT_CTRL_W)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(1)
                        .children((
                            Slider::new()
                                .width(160.0)
                                .minimum(min)
                                .maximum(max)
                                .step_frequency(step)
                                .value(value)
                                .vertical_alignment(VerticalAlignment::Center)
                                .on_value_changed(on_changed),
                            TextBlock::new()
                                .text(value_label)
                                .font_size(12.5)
                                .width(54.0)
                                .text_alignment(TextAlignment::Right)
                                .vertical_alignment(VerticalAlignment::Center),
                        )),
                )),
        )
        .into()
}

fn order_icon_btn(glyph: &str, enabled: bool, on_click: Callback<()>) -> View {
    hand_wrap(
        Button::new()
            .style(ButtonStyle::Subtle)
            .min_width(0.0)
            .width(28.0)
            .height(28.0)
            .padding(Thickness::uniform(0.0))
            .is_enabled(enabled)
            .horizontal_content_alignment(HorizontalAlignment::Center)
            .content(FontIcon::new().glyph(glyph).font_size(11.5))
            .on_click(on_click),
    )
    .into()
}

fn delete_icon_btn(on_click: Callback<()>) -> View {
    hand_wrap(
        Button::new()
            .style(ButtonStyle::Subtle)
            .min_width(0.0)
            .width(32.0)
            .height(32.0)
            .padding(Thickness::uniform(0.0))
            .horizontal_content_alignment(HorizontalAlignment::Center)
            .content(FontIcon::new().glyph("\u{E74D}").font_size(13.5))
            .on_click(on_click),
    )
    .into()
}
