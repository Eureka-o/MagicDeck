//! WinUI page for SolarSwitch automatic Windows light/dark theme switching,
//! cursor scheme switching, pre-switch reminders (default 5 min), and manual-change
//! reminders. All background execution lives in MagicDeck's single tray host.
use std::rc::Rc;
use windows_reactor::*;

use super::components::{
    combo_row_enabled, combo_row_enabled_sub, combo_row_width, grouped_card_with_dividers,
    hand_btn_tooltip, hand_btn_wide, section_title, toggle_row, UiColors, DYNAMIC_COMBO_MIN_WIDTH,
};
use super::main_window::{MainMsg, MainWindow};
#[cfg(feature = "auto-theme-p5")]
use crate::app::auto_theme::ThemeTarget;
use crate::app::auto_theme::{AutoThemeConfig, Strategy};
use crate::features::auto_theme::config::Record;
use crate::features::auto_theme::cursor::{self, CursorConfig};
use crate::features::auto_theme::notify::{self, NotifyConfig, ToastAction};
#[cfg(feature = "auto-theme-p5")]
use crate::features::auto_theme::{
    config::Permission,
    location::{self, PermissionRequest, PermissionResult},
    provider::{native::WindowsTheme, Personalize},
    tray,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScheduleMode {
    Off,
    SunEvents,
    Fixed,
}

const SCHEDULE_MODE_OPTIONS: [ScheduleMode; 3] = [
    ScheduleMode::Off,
    ScheduleMode::SunEvents,
    ScheduleMode::Fixed,
];
const LEAD_MINUTES_OPTIONS: [u16; 6] = [1, 3, 5, 10, 15, 30];

#[derive(Clone)]
pub enum AutoThemeMsg {
    Refresh,
    SelectScheduleMode(Option<usize>),
    RefreshLocation,
    #[cfg(feature = "auto-theme-p5")]
    LocationTimeout(u64),
    EditLightTime(String),
    EditDarkTime(String),
    ApplyTimes,
    CancelPermission,
    #[cfg(feature = "auto-theme-p5")]
    PermissionDone(u64, PermissionResult),
    QuickAction(ToastAction, notify::ActionTarget),
    ToggleCursorEnabled(bool),
    SelectLightCursor(Option<usize>),
    SelectDarkCursor(Option<usize>),
    ReloadCursorSchemes,
    TogglePreNotify(bool),
    SelectNotifyMinutes(Option<usize>),
    ToggleManualNotify(bool),
}

pub struct AutoThemeState {
    record: Record,
    #[cfg(feature = "auto-theme-p5")]
    status: Option<tray::Status>,
    #[cfg(feature = "auto-theme-p5")]
    actual: crate::features::auto_theme::coordinator::Observation,
    #[cfg(feature = "auto-theme-p5")]
    waiting_for_fix: Option<(u64, ComponentTimer)>,
    light_text: String,
    dark_text: String,
    cursor_cfg: CursorConfig,
    cursor_schemes: Vec<String>,
    cursor_schemes_revision: u64,
    notify_cfg: NotifyConfig,
    loaded: bool,
    err: Option<String>,
    info: Option<(InfoBarSeverity, String)>,
    strategy_revision: u64,
    perm_seq: u64,
    perm_pending: bool,
    #[cfg(feature = "auto-theme-p5")]
    perm_request: Option<PermissionRequest>,
}

impl Default for AutoThemeState {
    fn default() -> Self {
        let record = Record::default();
        Self {
            light_text: format_minute(record.config.light_minute),
            dark_text: format_minute(record.config.dark_minute),
            record,
            #[cfg(feature = "auto-theme-p5")]
            status: None,
            #[cfg(feature = "auto-theme-p5")]
            actual: Default::default(),
            #[cfg(feature = "auto-theme-p5")]
            waiting_for_fix: None,
            cursor_cfg: CursorConfig::default(),
            cursor_schemes: Vec::new(),
            cursor_schemes_revision: 0,
            notify_cfg: NotifyConfig::default(),
            loaded: false,
            err: None,
            info: None,
            strategy_revision: 0,
            perm_seq: 0,
            perm_pending: false,
            #[cfg(feature = "auto-theme-p5")]
            perm_request: None,
        }
    }
}

fn tr(en: &'static str, zh: &'static str, ru: &'static str) -> String {
    match crate::i18n::resolved_lang() {
        "zh" => zh.to_string(),
        "ru" => ru.to_string(),
        _ => en.to_string(),
    }
}

fn format_minute(m: u16) -> String {
    format!("{:02}:{:02}", m / 60, m % 60)
}

fn parse_minute(s: &str) -> Option<u16> {
    let trimmed = s.trim();
    let b = trimmed.as_bytes();
    if b.len() != 5
        || b[2] != b':'
        || !b[..2].iter().all(u8::is_ascii_digit)
        || !b[3..].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let h = trimmed[..2].parse::<u16>().ok()?;
    let m = trimmed[3..].parse::<u16>().ok()?;
    (h < 24 && m < 60).then_some(h * 60 + m)
}

fn parse_times(a: &str, b: &str) -> Option<(u16, u16)> {
    let m1 = parse_minute(a)?;
    let m2 = parse_minute(b)?;
    (m1 != m2).then_some((m1, m2))
}

#[cfg(feature = "auto-theme-p5")]
fn degrees(hundredths: i16) -> String {
    format!("{:.2}°", f64::from(hundredths) / 100.0)
}

#[cfg(feature = "auto-theme-p5")]
#[derive(Debug, PartialEq)]
enum FixResult {
    Pending,
    Refreshed,
    Fallback,
    NoSunEvents,
    Interrupted,
}

#[cfg(feature = "auto-theme-p5")]
fn fix_result(requested: u64, record: Record, status: Option<&tray::Status>) -> FixResult {
    if record.revision != requested || !record.config.needs_location() {
        return FixResult::Interrupted;
    }
    let Some(status) = status.filter(|s| s.revision == requested) else {
        return FixResult::Pending;
    };
    match status.code.as_str() {
        "busy" | "locating" => FixResult::Pending,
        "locked" | "gaming" | "conflict" | "stopped" | "invalid" | "stale" => {
            FixResult::Interrupted
        }
        _ if status.reason == "fixed_fallback" && status.position.is_some() => {
            FixResult::NoSunEvents
        }
        _ if status.reason == "fixed_fallback" => FixResult::Fallback,
        "applied" | "aligned" | "manual" | "postponed" | "skipped" | "early"
            if record.permission == Permission::Allowed
                && status.reason == "sun"
                && status.position.is_some()
                && status.next_utc_ms.is_some()
                && status.next_target.is_some() =>
        {
            FixResult::Refreshed
        }
        _ => FixResult::Interrupted,
    }
}

impl AutoThemeState {
    fn selected_mode(&self) -> ScheduleMode {
        // Reflect the user's choice while the Windows permission dialog is open.
        if self.perm_pending {
            ScheduleMode::SunEvents
        } else if !self.record.config.enabled {
            ScheduleMode::Off
        } else {
            match self.record.config.strategy {
                Strategy::SunEvents => ScheduleMode::SunEvents,
                Strategy::Fixed => ScheduleMode::Fixed,
            }
        }
    }

    fn locating(&self) -> bool {
        #[cfg(feature = "auto-theme-p5")]
        {
            self.awaiting_location()
                || self
                    .status
                    .as_ref()
                    .is_some_and(|s| s.revision == self.record.revision && s.code == "locating")
        }
        #[cfg(not(feature = "auto-theme-p5"))]
        {
            false
        }
    }

    #[cfg(feature = "auto-theme-p5")]
    fn display_position(&self) -> Option<tray::RoundedPosition> {
        let status = self.status.as_ref()?;
        if self.perm_pending
            || self.locating()
            || !self.record.config.needs_location()
            || self.record.permission != Permission::Allowed
            || status.revision != self.record.revision
            || !matches!(status.reason.as_str(), "sun" | "fixed_fallback")
        {
            return None;
        }
        status.position
    }

    fn location_label(&self) -> String {
        if self.perm_pending {
            return tr(
                "Waiting for Windows location permission…",
                "正在等待 Windows 定位授权…",
                "Ожидание разрешения Windows…",
            );
        }
        if self.locating() {
            return tr(
                "Getting coordinates…",
                "正在获取经纬度…",
                "Определяем координаты…",
            );
        }
        #[cfg(feature = "auto-theme-p5")]
        {
            if let Some(point) = self.display_position() {
                return format!(
                    "{} {}    {} {}",
                    tr("Longitude", "经度", "Долгота"),
                    degrees(point.longitude),
                    tr("Latitude", "纬度", "Широта"),
                    degrees(point.latitude)
                );
            }
            if self.record.permission == Permission::Denied {
                return tr(
                    "Location access denied",
                    "未获得定位权限",
                    "Доступ к геолокации запрещён",
                );
            }
        }
        tr(
            "Coordinates unavailable",
            "暂时无法获取经纬度",
            "Координаты недоступны",
        )
    }

    pub(super) fn take_notice(&mut self) -> Option<(InfoBarSeverity, String)> {
        self.info.take()
    }

    pub(super) fn awaiting_location(&self) -> bool {
        #[cfg(feature = "auto-theme-p5")]
        {
            self.waiting_for_fix.is_some()
        }
        #[cfg(not(feature = "auto-theme-p5"))]
        {
            false
        }
    }

    #[cfg(feature = "auto-theme-p5")]
    fn finish_refresh(&mut self) {
        let Some((requested, _)) = self.waiting_for_fix.as_ref() else {
            return;
        };
        match fix_result(*requested, self.record, self.status.as_ref()) {
            FixResult::Pending => return,
            FixResult::Refreshed => {
                self.err = None;
                self.info = Some((
                    InfoBarSeverity::Success,
                    tr(
                        "Location refreshed. Sunrise and sunset times updated.",
                        "地理位置刷新成功，已更新日出日落时间。",
                        "Геопозиция обновлена. Время восхода и заката пересчитано.",
                    ),
                ));
            }
            FixResult::NoSunEvents => {
                self.err = None;
                self.info = Some((InfoBarSeverity::Warning, tr(
                    "Location refreshed. No sunrise or sunset is available. Using backup times.",
                    "地理位置已刷新，当地暂无可用的日出日落时间，暂按备用时间执行。",
                    "Геопозиция обновлена. Нет времени восхода или заката, используется резервное расписание.",
                )));
            }
            FixResult::Fallback => {
                self.err = Some(tr(
                    "Location unavailable. Using your saved fixed times.",
                    "定位暂不可用，已按备用时间执行。请检查 Windows 定位服务后重试。",
                    "Геопозиция недоступна. Используется сохранённое расписание.",
                ))
            }
            FixResult::Interrupted => {
                self.err = Some(tr(
                    "Location refresh interrupted. Check the schedule status and try again.",
                    "本次定位未完成，请检查自动切换状态后重试。",
                    "Обновление геопозиции прервано. Проверьте состояние расписания.",
                ))
            }
        }
        self.waiting_for_fix = None;
    }

    pub fn enter(&mut self) {
        self.refresh(!self.loaded);
    }

    pub fn refresh(&mut self, force_times: bool) {
        self.loaded = true;
        self.cursor_cfg = cursor::read_cursor_config();
        self.cursor_schemes = cursor::list_cursor_schemes().all();
        self.notify_cfg = notify::read_notify_config();
        #[cfg(feature = "auto-theme-p5")]
        {
            match tray::read_config() {
                Ok(r) => {
                    let prev_times = (
                        self.record.config.light_minute,
                        self.record.config.dark_minute,
                    );
                    let next_times = (r.config.light_minute, r.config.dark_minute);
                    self.record = r;
                    if force_times || prev_times != next_times {
                        self.light_text = format_minute(next_times.0);
                        self.dark_text = format_minute(next_times.1);
                    }
                    self.actual = WindowsTheme.read();
                    self.status = tray::read_status();
                    self.finish_refresh();
                }
                Err(_) => {
                    self.waiting_for_fix = None;
                    self.status = None;
                    self.err = Some(tr(
                        "Could not read automatic theme settings.",
                        "无法读取自动切换主题设置。",
                        "Не удалось прочитать настройки автопереключения темы.",
                    ));
                }
            }
        }
        #[cfg(not(feature = "auto-theme-p5"))]
        {
            let _ = force_times;
            if let Some(r) = crate::features::auto_theme::settings::record() {
                self.record = r;
                self.light_text = format_minute(r.config.light_minute);
                self.dark_text = format_minute(r.config.dark_minute);
            }
        }
    }

    fn cancel_permission(&mut self) {
        self.perm_pending = false;
        self.perm_seq = self.perm_seq.wrapping_add(1);
        #[cfg(feature = "auto-theme-p5")]
        {
            self.perm_request.take();
        }
    }

    fn save_schedule(&mut self, draft: AutoThemeConfig) {
        self.cancel_permission();
        self.err = None;
        self.info = None;
        #[cfg(feature = "auto-theme-p5")]
        {
            match tray::save_config_expected(draft, self.record.revision) {
                Ok(r) => {
                    self.waiting_for_fix = None;
                    self.record = r;
                    self.light_text = format_minute(r.config.light_minute);
                    self.dark_text = format_minute(r.config.dark_minute);
                    self.status = tray::read_status();
                    let message = if r.config.enabled {
                        tr(
                            "Schedule saved.",
                            "切换时间已保存。",
                            "Расписание сохранено.",
                        )
                    } else {
                        tr(
                            "Automatic switching turned off.",
                            "已关闭自动切换。",
                            "Автопереключение выключено.",
                        )
                    };
                    self.info = Some((InfoBarSeverity::Success, message));
                }
                Err(e) => {
                    self.refresh(false);
                    self.err = Some(e);
                }
            }
        }
        #[cfg(not(feature = "auto-theme-p5"))]
        {
            let _ = draft;
            self.err = Some(tr(
                "This build does not include the automatic theme scheduler.",
                "当前构建未启用自动切换主题调度器。",
                "Эта сборка не включает планировщик автотемы.",
            ));
        }
    }

    fn save_sun_strategy(&mut self, draft: AutoThemeConfig, ctx: &ComponentContext<MainWindow>) {
        if self.perm_pending || self.awaiting_location() {
            return;
        }
        self.cancel_permission();
        self.err = None;
        self.info = None;
        #[cfg(feature = "auto-theme-p5")]
        {
            self.perm_seq = self.perm_seq.wrapping_add(1);
            let seq = self.perm_seq;
            let rev = self.record.revision;
            let done = ctx.completion();
            match location::request_permission(rev, draft, move |res| {
                let _ = done.complete(MainMsg::AutoTheme(AutoThemeMsg::PermissionDone(seq, res)));
            }) {
                Ok(req) => {
                    self.perm_pending = true;
                    self.perm_request = Some(req);
                }
                Err(_) => {
                    if self.record.permission == Permission::Allowed {
                        self.err = Some(tr(
                            "Location refresh failed; keeping existing location permission.",
                            "刷新定位失败，已保留现有定位权限，请稍后重试。",
                            "Не удалось обновить геопозицию; текущее разрешение сохранено.",
                        ));
                    } else {
                        self.err = Some(tr(
                            "Location unavailable; using saved fixed times temporarily.",
                            "定位暂不可用，将暂按已保存的固定时间执行。",
                            "Геолокация недоступна; временно используется фиксированное время.",
                        ));
                        match tray::save_config_permission_unavailable(draft, rev) {
                            Ok(r) => {
                                self.record = r;
                                self.status = None;
                            }
                            Err(err) => self.err = Some(err),
                        }
                    }
                }
            }
        }
        #[cfg(not(feature = "auto-theme-p5"))]
        {
            let _ = (draft, ctx);
            self.err = Some(tr(
                "The automatic theme scheduler is unavailable in this build.",
                "当前构建未启用自动切换主题调度器。",
                "Эта сборка не включает планировщик автотемы.",
            ));
        }
    }

    fn save_cursor(&mut self, next: CursorConfig) {
        self.err = None;
        match cursor::save_cursor_config(&next) {
            Ok(()) => {
                self.cursor_cfg = next;
                self.info = Some((
                    InfoBarSeverity::Success,
                    tr(
                        "Cursor switching preferences saved.",
                        "已保存深浅模式光标切换设置。",
                        "Настройки переключения курсора сохранены.",
                    ),
                ));
            }
            Err(e) => self.err = Some(e),
        }
    }

    fn save_notify(&mut self, next: NotifyConfig) {
        self.err = None;
        match notify::save_notify_config(&next) {
            Ok(()) => {
                self.notify_cfg = next;
                self.info = Some((
                    InfoBarSeverity::Success,
                    tr(
                        "Notification preferences saved.",
                        "已保存消息提醒设置。",
                        "Настройки уведомлений сохранены.",
                    ),
                ));
            }
            Err(e) => self.err = Some(e),
        }
    }

    pub fn update(&mut self, msg: AutoThemeMsg, ctx: &ComponentContext<MainWindow>) {
        match msg {
            AutoThemeMsg::Refresh => self.refresh(false),
            AutoThemeMsg::RefreshLocation => {
                if self.record.config.needs_location() {
                    self.save_sun_strategy(self.record.config, ctx);
                }
            }
            #[cfg(feature = "auto-theme-p5")]
            AutoThemeMsg::LocationTimeout(rev) => {
                if self
                    .waiting_for_fix
                    .as_ref()
                    .is_some_and(|(r, _)| *r == rev)
                {
                    self.refresh(false);
                    if self.waiting_for_fix.take().is_some() {
                        self.status = None;
                        self.err = Some(tr(
                            "Location refresh timed out. Check the tray service and try again.",
                            "刷新地理位置超时，请检查 MagicDeck 托盘是否运行后重试。",
                            "Время ожидания геопозиции истекло. Проверьте работу службы в трее.",
                        ));
                    }
                }
            }
            AutoThemeMsg::SelectScheduleMode(idx) => {
                let Some(mode) = idx.and_then(|i| SCHEDULE_MODE_OPTIONS.get(i).copied()) else {
                    return;
                };
                if mode == self.selected_mode() {
                    return;
                }
                if self.perm_pending {
                    self.strategy_revision = self.strategy_revision.wrapping_add(1);
                    return;
                }
                let draft = match mode {
                    ScheduleMode::Off => AutoThemeConfig {
                        enabled: false,
                        ..self.record.config
                    },
                    ScheduleMode::SunEvents => AutoThemeConfig {
                        enabled: true,
                        strategy: Strategy::SunEvents,
                        ..self.record.config
                    },
                    ScheduleMode::Fixed => AutoThemeConfig {
                        enabled: true,
                        strategy: Strategy::Fixed,
                        ..self.record.config
                    },
                };
                if draft.needs_location() {
                    self.save_sun_strategy(draft, ctx);
                } else {
                    self.save_schedule(draft);
                }
                if self.selected_mode() != mode {
                    self.strategy_revision = self.strategy_revision.wrapping_add(1);
                }
            }
            AutoThemeMsg::EditLightTime(s) => self.light_text = s,
            AutoThemeMsg::EditDarkTime(s) => self.dark_text = s,
            AutoThemeMsg::ApplyTimes => {
                let Some((light_minute, dark_minute)) =
                    parse_times(&self.light_text, &self.dark_text)
                else {
                    self.err = Some(tr(
                        "Enter two different valid times in HH:mm format.",
                        "请输入两个不同且有效的 HH:mm 时间。",
                        "Введите два разных корректных времени в формате ЧЧ:ММ.",
                    ));
                    return;
                };
                let draft = AutoThemeConfig {
                    light_minute,
                    dark_minute,
                    ..self.record.config
                };
                self.save_schedule(draft);
            }
            AutoThemeMsg::CancelPermission => {
                self.cancel_permission();
                self.strategy_revision = self.strategy_revision.wrapping_add(1);
            }
            #[cfg(feature = "auto-theme-p5")]
            AutoThemeMsg::PermissionDone(seq, res) => {
                if !self.perm_pending || seq != self.perm_seq {
                    return;
                }
                self.perm_pending = false;
                self.perm_request.take();
                match tray::save_config_after_permission(res) {
                    Ok(r) => {
                        let refreshing = r.config.needs_location();
                        self.record = r;
                        self.status = None;
                        self.err = None;
                        if r.permission != Permission::Allowed {
                            self.err = Some(tr(
                                "Allow location in Windows settings, then refresh. Using saved fixed times.",
                                "未获得定位权限，暂按备用时间执行。请在 Windows 设置中允许定位后重试。",
                                "Разрешите геолокацию в Windows и обновите. Пока действует фиксированное расписание.",
                            ));
                        } else if refreshing {
                            let timer = ctx.set_timeout(
                                std::time::Duration::from_secs(18),
                                MainMsg::AutoTheme(AutoThemeMsg::LocationTimeout(r.revision)),
                            );
                            self.waiting_for_fix = Some((r.revision, timer));
                        }
                        if r.permission == Permission::Allowed {
                            self.refresh(false);
                        }
                    }
                    Err(e) => {
                        self.err = Some(e);
                        self.strategy_revision = self.strategy_revision.wrapping_add(1);
                    }
                }
            }
            AutoThemeMsg::QuickAction(action, target) => {
                if self.action_target() != Some(target) {
                    return;
                }
                self.err = None;
                match notify::enqueue_action(action, Some(target)) {
                    Ok(()) => {
                        self.info = Some((
                            InfoBarSeverity::Informational,
                            match action {
                                ToastAction::SwitchNow => tr(
                                    "Requested immediate theme switch.",
                                    "已请求立即切换主题。",
                                    "Запрошено немедленное переключение.",
                                ),
                                ToastAction::PostponeMinutes(_) => tr(
                                    "Postponement requested.",
                                    "已请求将本次切换推迟 1 小时。",
                                    "Запрошена отсрочка на один час.",
                                ),
                                ToastAction::SkipCurrent => tr(
                                    "Skip requested.",
                                    "已请求跳过本次切换。",
                                    "Отправлен запрос на пропуск переключения.",
                                ),
                                ToastAction::RestoreAuto => tr(
                                    "Requested default schedule restore.",
                                    "已请求恢复默认切换方案。",
                                    "Отправлен запрос на восстановление расписания по умолчанию.",
                                ),
                            },
                        ));
                    }
                    Err(e) => self.err = Some(e),
                }
            }
            AutoThemeMsg::ToggleCursorEnabled(on) => {
                if on == self.cursor_cfg.enabled {
                    return;
                }
                let next = CursorConfig {
                    enabled: on,
                    ..self.cursor_cfg.clone()
                };
                self.save_cursor(next);
            }
            AutoThemeMsg::SelectLightCursor(idx) => {
                let Some(i) = idx else { return };
                let scheme = if i == 0 {
                    String::new()
                } else {
                    self.cursor_schemes.get(i - 1).cloned().unwrap_or_default()
                };
                if scheme == self.cursor_cfg.light_scheme {
                    return;
                }
                let next = CursorConfig {
                    light_scheme: scheme,
                    ..self.cursor_cfg.clone()
                };
                self.save_cursor(next);
            }
            AutoThemeMsg::SelectDarkCursor(idx) => {
                let Some(i) = idx else { return };
                let scheme = if i == 0 {
                    String::new()
                } else {
                    self.cursor_schemes.get(i - 1).cloned().unwrap_or_default()
                };
                if scheme == self.cursor_cfg.dark_scheme {
                    return;
                }
                let next = CursorConfig {
                    dark_scheme: scheme,
                    ..self.cursor_cfg.clone()
                };
                self.save_cursor(next);
            }
            AutoThemeMsg::ReloadCursorSchemes => {
                self.cursor_schemes = cursor::list_cursor_schemes().all();
                self.cursor_schemes_revision = self.cursor_schemes_revision.wrapping_add(1);
                self.info = Some((
                    InfoBarSeverity::Success,
                    tr(
                        "Cursor scheme list refreshed.",
                        "已刷新本机光标方案列表。",
                        "Список схем курсора обновлён.",
                    ),
                ));
            }
            AutoThemeMsg::TogglePreNotify(on) => {
                if on == self.notify_cfg.pre_switch_enabled {
                    return;
                }
                let next = NotifyConfig {
                    pre_switch_enabled: on,
                    ..self.notify_cfg
                };
                self.save_notify(next);
            }
            AutoThemeMsg::SelectNotifyMinutes(idx) => {
                let Some(i) = idx else { return };
                let Some(&mins) = LEAD_MINUTES_OPTIONS.get(i) else {
                    return;
                };
                if mins == self.notify_cfg.minutes_before {
                    return;
                }
                let next = NotifyConfig {
                    minutes_before: mins,
                    ..self.notify_cfg
                };
                self.save_notify(next);
            }
            AutoThemeMsg::ToggleManualNotify(on) => {
                if on == self.notify_cfg.manual_change_enabled {
                    return;
                }
                let next = NotifyConfig {
                    manual_change_enabled: on,
                    ..self.notify_cfg
                };
                self.save_notify(next);
            }
        }
    }

    fn action_target(&self) -> Option<notify::ActionTarget> {
        #[cfg(feature = "auto-theme-p5")]
        {
            let s = self.status.as_ref()?;
            if !self.record.config.enabled
                || self.perm_pending
                || self.awaiting_location()
                || s.revision != self.record.revision
                || !matches!(
                    s.code.as_str(),
                    "applied" | "aligned" | "manual" | "postponed" | "skipped" | "early"
                )
            {
                return None;
            }
            Some(notify::ActionTarget {
                revision: s.revision,
                at_ms: s.next_utc_ms?,
            })
        }
        #[cfg(not(feature = "auto-theme-p5"))]
        {
            None
        }
    }

    fn current_appearance(&self) -> String {
        #[cfg(feature = "auto-theme-p5")]
        match (self.actual.apps, self.actual.system) {
            (Some(ThemeTarget::Light), Some(ThemeTarget::Light)) => {
                return tr("Light mode", "当前为浅色模式", "Светлая тема")
            }
            (Some(ThemeTarget::Dark), Some(ThemeTarget::Dark)) => {
                return tr("Dark mode", "当前为深色模式", "Тёмная тема")
            }
            (Some(_), Some(_)) => {
                return tr(
                    "Custom Windows colors",
                    "系统与应用使用不同模式",
                    "Разные темы системы и приложений",
                )
            }
            _ => {}
        }
        tr("Windows theme", "Windows 主题", "Тема Windows")
    }

    fn status_summary(&self) -> String {
        if self.perm_pending && !self.record.config.enabled {
            return tr(
                "Enabling sunrise and sunset…",
                "正在启用日出日落模式…",
                "Включаем режим восхода и заката…",
            );
        }
        if !self.record.config.enabled {
            return tr(
                "Automatic theme switching is turned off.",
                "自动切换主题已关闭（不改动当前系统主题与光标）。",
                "Автопереключение темы выключено.",
            );
        }
        #[cfg(feature = "auto-theme-p5")]
        {
            if let Some(status) = &self.status {
                let base = match status.code.as_str() {
                    "applied" | "aligned" => tr(
                        "Windows theme is synchronized.",
                        "Windows 主题已同步。",
                        "Тема Windows синхронизирована.",
                    ),
                    "locating" => tr(
                        "Determining local sunrise and sunset…",
                        "正在获取本地日出日落时间…",
                        "Определяем местный восход и закат…",
                    ),
                    "early" => tr(
                        "Switched early. The schedule resumes at the planned time.",
                        "已提前切换，到原计划时间后继续自动切换。",
                        "Тема переключена заранее. Расписание возобновится в назначенное время.",
                    ),
                    "postponed" => tr(
                        "Switch postponed.",
                        "已推迟本次切换。",
                        "Переключение отложено.",
                    ),
                    "skipped" => tr(
                        "Upcoming switch skipped.",
                        "已跳过本次切换。",
                        "Ближайшее переключение пропущено.",
                    ),
                    "manual" => tr(
                        "Keeping manual change until the next scheduled switch.",
                        "已保留手动改色至下一次切换。",
                        "Ручная настройка сохранена до следующего переключения.",
                    ),
                    "locked" => tr(
                        "Paused while screen is locked.",
                        "锁屏期间暂缓切换。",
                        "Приостановлено на экране блокировки.",
                    ),
                    "gaming" => tr(
                        "Paused while a game is active.",
                        "游戏运行期间暂缓切换。",
                        "Приостановлено во время игры.",
                    ),
                    "conflict" => tr(
                        "Standalone SolarSwitch is running; exit it to avoid duplicate switching/notifications.",
                        "检测到独立版 SolarSwitch 正在运行，已避让以防重复切换和重复通知。",
                        "Запущен отдельный SolarSwitch; переключение приостановлено во избежание дублей.",
                    ),
                    "partial" | "unavailable" | "invalid" | "stale" => tr(
                        "Could not update theme; check Windows settings.",
                        "暂时无法更新主题，请检查 Windows 设置。",
                        "Не удалось обновить тему; проверьте настройки Windows.",
                    ),
                    _ => tr(
                        "Waiting for the MagicDeck tray service.",
                        "等待 MagicDeck 托盘服务响应。",
                        "Ожидание фоновой службы MagicDeck.",
                    ),
                };
                let mut parts = vec![base];
                if status.reason == "fixed_fallback" {
                    parts.push(tr(
                        "Temporarily using fixed times.",
                        "暂按固定时间执行。",
                        "Временно используется фиксированное время.",
                    ));
                }
                if let Some(ts) = status
                    .next_utc_ms
                    .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
                {
                    if matches!(status.code.as_str(), "applied" | "aligned") {
                        parts.remove(0);
                    }
                    let local = ts.with_timezone(&chrono::Local);
                    let short = local.date_naive() == chrono::Local::now().date_naive();
                    let local = local.format(if short { "%H:%M" } else { "%m-%d %H:%M" });
                    let target = match status.next_target {
                        Some(ThemeTarget::Light) => tr("to light", "→ 浅色模式", "на светлую"),
                        Some(ThemeTarget::Dark) => tr("to dark", "→ 深色模式", "на тёмную"),
                        None => String::new(),
                    };
                    if matches!(status.code.as_str(), "skipped" | "early") {
                        return parts.join(" · ");
                    }
                    parts.push(format!(
                        "{} {} {}",
                        tr("Next switch", "下次切换", "Следующее переключение"),
                        local,
                        target
                    ));
                }
                return parts.join(" · ");
            }
        }
        tr(
            "Enabled. Waiting for the MagicDeck tray service.",
            "已启用，等待 MagicDeck 托盘服务同步。",
            "Включено. Ожидание службы MagicDeck.",
        )
    }

    pub(super) fn render(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> Vec<View> {
        let mode = self.selected_mode();
        let lang = crate::i18n::resolved_lang();

        let status_left = Grid::new()
            .columns([GridLength::Auto, GridLength::Star(1.0)])
            .column_spacing(14.0)
            .grid_column(0)
            .children((
                FontIcon::new()
                    .glyph("\u{E706}")
                    .font_size(18.0)
                    .foreground(c.secondary)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0),
                StackPanel::new()
                    .spacing(3.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(1)
                    .children((
                        TextBlock::new()
                            .text(self.current_appearance())
                            .font_size(16.0)
                            .font_weight(FontWeight::SEMI_BOLD)
                            .text_wrapping(TextWrapping::Wrap),
                        TextBlock::new()
                            .text(self.status_summary())
                            .font_size(12.5)
                            .foreground(c.secondary)
                            .text_wrapping(TextWrapping::Wrap),
                    )),
            ));

        let top_row: View = if let Some(target) = self.action_target() {
            #[cfg(feature = "auto-theme-p5")]
            let code = self
                .status
                .as_ref()
                .map(|s| s.code.as_str())
                .unwrap_or_default();
            #[cfg(not(feature = "auto-theme-p5"))]
            let code = "";
            let exceptional = matches!(code, "manual" | "skipped" | "postponed" | "early");
            let mut buttons: Vec<KeyedView> = Vec::with_capacity(4);
            if exceptional {
                // Keep Reset on the far left of the right-aligned group so the three primary
                // action buttons stay anchored at the exact same positions.
                buttons.push(keyed(
                    "at-reset",
                    hand_btn_tooltip(
                        &tr("Reset", "重置", "Сбросить"),
                        Some(&tr(
                            "Restore default schedule",
                            "恢复默认切换方案",
                            "Восстановить расписание по умолчанию",
                        )),
                        false,
                        true,
                        0.0,
                        ctx.message(MainMsg::AutoTheme(AutoThemeMsg::QuickAction(
                            ToastAction::RestoreAuto,
                            target,
                        ))),
                    ),
                ));
            }
            buttons.push(keyed(
                "at-switch",
                hand_btn_wide(
                    &tr("Switch now", "立即切换", "Переключить"),
                    true,
                    true,
                    0.0,
                    ctx.message(MainMsg::AutoTheme(AutoThemeMsg::QuickAction(
                        ToastAction::SwitchNow,
                        target,
                    ))),
                ),
            ));
            buttons.push(keyed(
                "at-postpone",
                hand_btn_wide(
                    &tr("Postpone 1h", "推迟 1 小时", "Отложить на 1 ч"),
                    false,
                    true,
                    0.0,
                    ctx.message(MainMsg::AutoTheme(AutoThemeMsg::QuickAction(
                        ToastAction::PostponeMinutes(60),
                        target,
                    ))),
                ),
            ));
            buttons.push(keyed(
                "at-skip",
                hand_btn_wide(
                    &tr("Skip once", "跳过本次", "Пропустить"),
                    false,
                    true,
                    0.0,
                    ctx.message(MainMsg::AutoTheme(AutoThemeMsg::QuickAction(
                        ToastAction::SkipCurrent,
                        target,
                    ))),
                ),
            ));
            Border::new()
                .padding(Thickness::new(18.0, 14.0, 18.0, 14.0))
                .content(
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(16.0)
                        .children((
                            status_left,
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(8.0)
                                .horizontal_alignment(HorizontalAlignment::Right)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(1)
                                .keyed_children(buttons),
                        )),
                )
                .into()
        } else {
            Border::new()
                .padding(Thickness::new(18.0, 14.0, 18.0, 14.0))
                .content(status_left)
                .into()
        };

        let selected_idx = SCHEDULE_MODE_OPTIONS.iter().position(|&m| m == mode);
        let mut schedule_rows: Vec<View> = vec![
            top_row,
            combo_row_enabled_sub(
                &tr("Switching schedule", "切换方式", "Расписание"),
                Some(&tr(
                    "MagicDeck appearance is set separately in Settings.",
                    "MagicDeck 自身外观可在「设置」中单独调整。",
                    "Оформление MagicDeck настраивается отдельно.",
                )),
                vec![
                    tr("Off", "关闭", "Выкл"),
                    tr("Sunrise and sunset", "日出日落", "Восход и закат"),
                    tr("Fixed times", "固定时间", "По времени"),
                ],
                selected_idx,
                DYNAMIC_COMBO_MIN_WIDTH,
                !self.perm_pending,
                format!("auto-theme-mode-{lang}-{}", self.strategy_revision),
                c,
                ctx.callback(|idx| MainMsg::AutoTheme(AutoThemeMsg::SelectScheduleMode(idx))),
            ),
        ];

        match mode {
            ScheduleMode::Off => {}
            ScheduleMode::Fixed => {
                let field = |label: String, value: &str, light: bool| {
                    TextBox::new()
                        .header(
                            TextBlock::new()
                                .text(label)
                                .text_wrapping(TextWrapping::Wrap),
                        )
                        .placeholder_text(if light { "07:00" } else { "19:00" })
                        .text(value.to_string())
                        .is_enabled(!self.perm_pending)
                        .on_text_changed(ctx.callback(move |s: Rc<str>| {
                            MainMsg::AutoTheme(if light {
                                AutoThemeMsg::EditLightTime(s.to_string())
                            } else {
                                AutoThemeMsg::EditDarkTime(s.to_string())
                            })
                        }))
                };
                let dirty = self.light_text != format_minute(self.record.config.light_minute)
                    || self.dark_text != format_minute(self.record.config.dark_minute);
                schedule_rows.push(
                    Border::new()
                        .padding(Thickness::new(18.0, 12.0, 18.0, 14.0))
                        .content(
                            Grid::new()
                                .columns([
                                    GridLength::Star(1.0),
                                    GridLength::Star(1.0),
                                    GridLength::Auto,
                                ])
                                .column_spacing(12.0)
                                .children((
                                    field(
                                        tr("Light starts", "浅色开始", "Светлая"),
                                        &self.light_text,
                                        true,
                                    )
                                    .grid_column(0),
                                    field(
                                        tr("Dark starts", "深色开始", "Тёмная"),
                                        &self.dark_text,
                                        false,
                                    )
                                    .grid_column(1),
                                    Border::new()
                                        .vertical_alignment(VerticalAlignment::Bottom)
                                        .grid_column(2)
                                        .content(hand_btn_wide(
                                            &tr("Apply", "应用时间", "Применить"),
                                            false,
                                            dirty && !self.perm_pending,
                                            0.0,
                                            ctx.message(MainMsg::AutoTheme(
                                                AutoThemeMsg::ApplyTimes,
                                            )),
                                        )),
                                )),
                        )
                        .into(),
                );
            }
            ScheduleMode::SunEvents => {
                let waiting = self.locating();
                let fallback = format!(
                    "{} / {}",
                    format_minute(self.record.config.light_minute),
                    format_minute(self.record.config.dark_minute)
                );
                let description = format!(
                    "{} · {}",
                    tr(
                        "Local calculation only. Backup times",
                        "仅在本机计算，备用时间",
                        "Расчёт на устройстве. Резервное время"
                    ),
                    fallback
                );
                let refresh = if self.perm_pending {
                    hand_btn_wide(
                        &tr("Cancel", "取消", "Отмена"),
                        false,
                        true,
                        0.0,
                        ctx.message(MainMsg::AutoTheme(AutoThemeMsg::CancelPermission)),
                    )
                } else {
                    hand_btn_wide(
                        &if waiting {
                            tr("Refreshing…", "正在定位…", "Обновление…")
                        } else {
                            tr("Refresh location", "刷新地理位置", "Обновить геопозицию")
                        },
                        false,
                        !waiting,
                        0.0,
                        ctx.message(MainMsg::AutoTheme(AutoThemeMsg::RefreshLocation)),
                    )
                };
                schedule_rows.push(
                    Border::new()
                        .padding(Thickness::new(18.0, 12.0, 18.0, 14.0))
                        .content(
                            Grid::new()
                                .columns([GridLength::Star(1.0), GridLength::Auto])
                                .column_spacing(12.0)
                                .children((
                                    StackPanel::new().spacing(3.0).grid_column(0).children((
                                        TextBlock::new()
                                            .text(self.location_label())
                                            .font_weight(FontWeight::SEMI_BOLD)
                                            .text_wrapping(TextWrapping::Wrap),
                                        TextBlock::new()
                                            .text(description)
                                            .font_size(12.0)
                                            .foreground(c.secondary)
                                            .text_wrapping(TextWrapping::Wrap),
                                    )),
                                    Border::new()
                                        .vertical_alignment(VerticalAlignment::Center)
                                        .grid_column(1)
                                        .content(refresh),
                                )),
                        )
                        .into(),
                );
            }
        }

        let none_label = tr("Do not change", "不更改", "Не менять");
        let mut scheme_items = vec![none_label];
        scheme_items.extend(self.cursor_schemes.iter().cloned());
        let light_idx = if self.cursor_cfg.light_scheme.is_empty() {
            Some(0)
        } else {
            self.cursor_schemes
                .iter()
                .position(|s| s.eq_ignore_ascii_case(&self.cursor_cfg.light_scheme))
                .map(|i| i + 1)
                .or(Some(0))
        };
        let dark_idx = if self.cursor_cfg.dark_scheme.is_empty() {
            Some(0)
        } else {
            self.cursor_schemes
                .iter()
                .position(|s| s.eq_ignore_ascii_case(&self.cursor_cfg.dark_scheme))
                .map(|i| i + 1)
                .or(Some(0))
        };

        let cursor_header: View = Grid::new()
            .margin(Thickness::new(0.0, 8.0, 0.0, 0.0))
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .column_spacing(12.0)
            .children((
                TextBlock::new()
                    .text(tr(
                        "Mouse cursor switching",
                        "深浅模式光标切换",
                        "Переключение курсора",
                    ))
                    .font_size(14.5)
                    .font_weight(FontWeight::SEMI_BOLD)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0),
                Border::new()
                    .horizontal_alignment(HorizontalAlignment::Right)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(1)
                    .content(hand_btn_wide(
                        &tr(
                            "Refresh cursor schemes",
                            "刷新光标方案列表",
                            "Обновить список схем",
                        ),
                        false,
                        true,
                        0.0,
                        ctx.message(MainMsg::AutoTheme(AutoThemeMsg::ReloadCursorSchemes)),
                    )),
            ))
            .into();

        let mut cursor_rows: Vec<View> = vec![toggle_row(
            Some("\u{E962}"),
            &tr(
                "Switch mouse cursor scheme with theme",
                "随深浅模式自动切换鼠标光标",
                "Переключать курсор вместе с темой",
            ),
            Some(&tr(
                "Uses installed Windows cursor schemes (HKCU custom first, then HKLM system).",
                "调用本机已安装的鼠标指针方案（优先用户自定义方案，其次系统方案）。",
                "Использует установленные схемы курсоров Windows.",
            )),
            self.cursor_cfg.enabled,
            true,
            c,
            ctx.callback(|on| MainMsg::AutoTheme(AutoThemeMsg::ToggleCursorEnabled(on))),
        )];
        if self.cursor_cfg.enabled {
            cursor_rows.push(combo_row_enabled(
                &tr(
                    "Light mode cursor scheme",
                    "浅色模式光标方案",
                    "Схема курсора (светлая)",
                ),
                scheme_items.clone(),
                light_idx,
                DYNAMIC_COMBO_MIN_WIDTH,
                true,
                format!("cursor-light-{lang}-{}", self.cursor_schemes_revision),
                ctx.callback(|idx| MainMsg::AutoTheme(AutoThemeMsg::SelectLightCursor(idx))),
            ));
            cursor_rows.push(combo_row_enabled(
                &tr(
                    "Dark mode cursor scheme",
                    "深色模式光标方案",
                    "Схема курсора (тёмная)",
                ),
                scheme_items,
                dark_idx,
                DYNAMIC_COMBO_MIN_WIDTH,
                true,
                format!("cursor-dark-{lang}-{}", self.cursor_schemes_revision),
                ctx.callback(|idx| MainMsg::AutoTheme(AutoThemeMsg::SelectDarkCursor(idx))),
            ));
        }

        let lead_items: Vec<String> = LEAD_MINUTES_OPTIONS
            .iter()
            .map(|m| match lang {
                "zh" => format!("{m} 分钟"),
                "ru" => format!("{m} мин"),
                _ => format!("{m} min"),
            })
            .collect();
        let lead_idx = LEAD_MINUTES_OPTIONS
            .iter()
            .position(|&m| m == self.notify_cfg.minutes_before)
            .or(Some(2));

        let mut notify_rows: Vec<View> = vec![toggle_row(
            Some("\u{EA8F}"),
            &tr(
                "Notify before scheduled switch",
                "切换前消息提醒",
                "Напоминать перед переключением",
            ),
            Some(&tr(
                "Switch now, postpone by an hour, or skip the switch from the notification.",
                "在通知中可以立即切换、推迟 1 小时或跳过本次。",
                "Из уведомления можно переключить тему, отложить на час или пропустить смену.",
            )),
            self.notify_cfg.pre_switch_enabled,
            true,
            c,
            ctx.callback(|on| MainMsg::AutoTheme(AutoThemeMsg::TogglePreNotify(on))),
        )];
        if self.notify_cfg.pre_switch_enabled {
            notify_rows.push(combo_row_width(
                &tr(
                    "Notify ahead of time",
                    "提前提醒时间",
                    "Предупреждать заранее",
                ),
                lead_items,
                lead_idx,
                DYNAMIC_COMBO_MIN_WIDTH,
                ctx.callback(|idx| MainMsg::AutoTheme(AutoThemeMsg::SelectNotifyMinutes(idx))),
            ));
        }
        notify_rows.push(toggle_row(
            Some("\u{E7E7}"),
            &tr(
                "Remind after manual theme change",
                "手动改色后提醒",
                "Напоминать после ручной смены темы",
            ),
            Some(&tr(
                "Keeps your manual theme until the next boundary and shows a notification to resume anytime.",
                "检测到手动改色后保留至下一次计划切换，并提醒可随时恢复自动切换。",
                "Сохраняет ручной выбор до следующего переключения с кнопкой возврата к авто.",
            )),
            self.notify_cfg.manual_change_enabled,
            true,
            c,
            ctx.callback(|on| MainMsg::AutoTheme(AutoThemeMsg::ToggleManualNotify(on))),
        ));

        let mut views = Vec::new();
        if let Some(err) = &self.err {
            views.push(
                Border::new()
                    .padding(Thickness::new(14.0, 10.0, 14.0, 10.0))
                    .content(
                        TextBlock::new()
                            .text(err.clone())
                            .foreground(c.warning)
                            .text_wrapping(TextWrapping::Wrap),
                    )
                    .into(),
            );
        }
        views.push(grouped_card_with_dividers(schedule_rows, c));
        views.push(cursor_header);
        views.push(grouped_card_with_dividers(cursor_rows, c));
        views.push(section_title(&tr(
            "Reminders & notifications",
            "消息提醒",
            "Уведомления и напоминания",
        )));
        views.push(grouped_card_with_dividers(notify_rows, c));
        views
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "auto-theme-p5")]
    fn solar_fixture() -> (Record, tray::Status) {
        let config = AutoThemeConfig {
            enabled: true,
            strategy: Strategy::SunEvents,
            ..Default::default()
        };
        let record = Record::default()
            .update_with_permission(config, Permission::Allowed)
            .unwrap();
        let status = tray::Status {
            revision: record.revision,
            code: "aligned".into(),
            reason: "sun".into(),
            next_utc_ms: Some(1_798_531_407_993),
            next_target: Some(ThemeTarget::Dark),
            position: Some(tray::RoundedPosition {
                longitude: 12148,
                latitude: 3123,
            }),
        };
        (record, status)
    }

    #[cfg(feature = "auto-theme-p5")]
    #[test]
    fn location_notice_requires_the_requested_verified_solar_plan() {
        let (record, mut status) = solar_fixture();
        let rev = record.revision;
        assert_eq!(fix_result(rev, record, None), FixResult::Pending);
        assert_eq!(fix_result(rev, record, Some(&status)), FixResult::Refreshed);
        status.revision -= 1;
        assert_eq!(fix_result(rev, record, Some(&status)), FixResult::Pending);
        status.revision = rev;
        status.code = "locating".into();
        assert_eq!(fix_result(rev, record, Some(&status)), FixResult::Pending);
        status.code = "aligned".into();
        status.reason = "fixed_fallback".into();
        assert_eq!(
            fix_result(rev, record, Some(&status)),
            FixResult::NoSunEvents
        );
        let point = status.position.take();
        assert_eq!(fix_result(rev, record, Some(&status)), FixResult::Fallback);
        status.reason = "sun".into();
        assert_eq!(
            fix_result(rev, record, Some(&status)),
            FixResult::Interrupted
        );
        status.position = point;
        let denied = Record {
            permission: Permission::Denied,
            ..record
        };
        assert_eq!(
            fix_result(rev, denied, Some(&status)),
            FixResult::Interrupted
        );
        let disabled = record.disabled_for_background().unwrap();
        assert_eq!(
            fix_result(rev, disabled, Some(&status)),
            FixResult::Interrupted
        );
        status.next_target = None;
        assert_eq!(
            fix_result(rev, record, Some(&status)),
            FixResult::Interrupted
        );
    }

    #[cfg(feature = "auto-theme-p5")]
    #[test]
    fn coordinates_follow_the_current_mode_permission_and_fix() {
        let (record, status) = solar_fixture();
        let mut state = AutoThemeState {
            record,
            status: Some(status),
            ..Default::default()
        };
        assert_eq!(state.selected_mode(), ScheduleMode::SunEvents);
        assert!(state.display_position().is_some());
        assert_eq!(degrees(12148), "121.48°");
        assert_eq!(degrees(3020), "30.20°");
        assert_eq!(degrees(-7), "-0.07°");
        assert_eq!(degrees(0), "0.00°");
        state.status.as_mut().unwrap().code = "locating".into();
        assert!(state.display_position().is_none());
        state.status.as_mut().unwrap().code = "aligned".into();
        state.record.permission = Permission::Denied;
        assert!(state.display_position().is_none());
        state.record.permission = Permission::Allowed;
        state.record.revision += 1;
        assert!(state.display_position().is_none());
        state.record.revision -= 1;
        state.record.config.strategy = Strategy::Fixed;
        assert_eq!(state.selected_mode(), ScheduleMode::Fixed);
        assert!(state.display_position().is_none());
        state.record.config.enabled = false;
        assert_eq!(state.selected_mode(), ScheduleMode::Off);
        state.perm_pending = true;
        assert_eq!(state.selected_mode(), ScheduleMode::SunEvents);
        assert!(state.display_position().is_none());
        state.cancel_permission();
        assert_eq!(state.selected_mode(), ScheduleMode::Off);
    }

    #[cfg(feature = "auto-theme-p5")]
    #[test]
    fn quick_actions_follow_tray_readiness() {
        let (record, status) = solar_fixture();
        let mut state = AutoThemeState {
            record,
            ..Default::default()
        };
        assert!(state.action_target().is_none());
        state.status = Some(status);
        assert!(state.action_target().is_some());
        for code in [
            "gaming", "locked", "conflict", "locating", "stopped", "busy", "partial",
        ] {
            state.status.as_mut().unwrap().code = code.into();
            assert!(state.action_target().is_none());
            assert_ne!(
                fix_result(record.revision, record, state.status.as_ref()),
                FixResult::Refreshed
            );
        }
        state.status.as_mut().unwrap().code = "postponed".into();
        assert!(state.action_target().is_some());
        state.perm_pending = true;
        assert!(state.action_target().is_none());
    }

    #[test]
    fn validates_fixed_schedule_times() {
        assert_eq!(parse_times("07:00", "19:00"), Some((420, 1140)));
        assert_eq!(parse_times(" 08:30 ", "21:15"), Some((510, 1275)));
        assert!(parse_times("07:00", "07:00").is_none());
        assert!(parse_times("24:00", "19:00").is_none());
        assert!(parse_times("7:00", "19:00").is_none());
    }

    #[test]
    fn maps_schedule_mode_combo_indices() {
        assert_eq!(
            SCHEDULE_MODE_OPTIONS
                .iter()
                .position(|&m| m == ScheduleMode::Off),
            Some(0)
        );
        assert_eq!(
            SCHEDULE_MODE_OPTIONS
                .iter()
                .position(|&m| m == ScheduleMode::SunEvents),
            Some(1)
        );
        assert_eq!(
            SCHEDULE_MODE_OPTIONS
                .iter()
                .position(|&m| m == ScheduleMode::Fixed),
            Some(2)
        );
        assert_eq!(SCHEDULE_MODE_OPTIONS.get(3), None);
    }
}
