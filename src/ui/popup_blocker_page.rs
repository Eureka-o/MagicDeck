use super::components::{
    grouped_card, grouped_card_with_dividers, hand_btn_wide, hand_wrap, UiColors,
};
use super::main_window::{MainMsg, MainWindow};
use crate::features::popup_blocker::{
    self, PickedWindowInfo, PopupConfig, PopupPosition, PopupRule, RuleAction, RuleSource,
    TitleMatch, TitleMatchMode, WindowRecord, RETENTION_DAY_OPTIONS,
};
use crate::native::win32;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use windows_reactor::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PopupSubView {
    #[default]
    Rules,
    Records,
}

#[derive(Clone, Debug)]
pub struct RuleDraft {
    /// `None` = creating a new rule; `Some(id)` = editing an existing rule.
    pub editing_id: Option<String>,
    pub source: RuleSource,
    pub app_name: String,
    pub exe_name: String,
    pub path_contains: String,
    pub display_name: String,
    pub window_class: String,
    pub title_mode: TitleMatchMode,
    pub title_pattern: String,
    pub position: PopupPosition,
    pub max_w: String,
    pub max_h: String,
    pub require_popup_or_topmost: bool,
    pub action: RuleAction,
}

impl RuleDraft {
    fn blank() -> Self {
        Self {
            editing_id: None,
            source: RuleSource::UserManual,
            app_name: String::new(),
            exe_name: String::new(),
            path_contains: String::new(),
            display_name: "广告弹窗".into(),
            window_class: String::new(),
            title_mode: TitleMatchMode::Contains,
            title_pattern: String::new(),
            position: PopupPosition::Any,
            max_w: String::new(),
            max_h: String::new(),
            require_popup_or_topmost: true,
            action: RuleAction::Close,
        }
    }

    fn from_rule(r: &PopupRule) -> Self {
        let (max_w, max_h) = match r.max_size {
            Some((w, h)) if w > 0 && h > 0 => (w.to_string(), h.to_string()),
            _ => (String::new(), String::new()),
        };
        let (title_mode, title_pattern) = match r.title_match.as_ref() {
            Some(tm) => (tm.mode, tm.pattern.clone()),
            None => (TitleMatchMode::Contains, String::new()),
        };
        Self {
            editing_id: Some(r.id.clone()),
            source: r.source,
            app_name: r.app_name.clone(),
            exe_name: r.exe_name.clone(),
            path_contains: r.path_contains.clone().unwrap_or_default(),
            display_name: r.display_name.clone(),
            window_class: r.window_class.clone().unwrap_or_default(),
            title_mode,
            title_pattern,
            position: r.position,
            max_w,
            max_h,
            require_popup_or_topmost: r.require_popup_or_topmost,
            action: r.action,
        }
    }

    fn into_rule(self) -> Result<PopupRule, String> {
        let exe = self.exe_name.trim().to_lowercase();
        if exe.is_empty() {
            return Err("请填写目标进程名（例如 wps.exe）".into());
        }
        if popup_blocker::is_hard_protected_exe(&exe) {
            return Err(format!("{exe} 属于系统关键进程，禁止加入拦截规则"));
        }
        let app_name = if self.app_name.trim().is_empty() {
            popup_blocker::app_display_name_from_exe(&exe)
        } else {
            self.app_name.trim().to_string()
        };
        let display_name = if self.display_name.trim().is_empty() {
            "广告弹窗".into()
        } else {
            self.display_name.trim().to_string()
        };
        let window_class = {
            let v = self.window_class.trim();
            if v.is_empty() {
                None
            } else {
                Some(v.to_string())
            }
        };
        let path_contains = {
            let v = self.path_contains.trim();
            if v.is_empty() {
                None
            } else {
                Some(v.to_string())
            }
        };
        let title_match = {
            let pat = self.title_pattern.trim();
            if pat.is_empty() {
                None
            } else {
                Some(TitleMatch {
                    mode: self.title_mode,
                    pattern: pat.to_string(),
                })
            }
        };
        let mw = self.max_w.trim().parse::<i32>().ok().unwrap_or(0);
        let mh = self.max_h.trim().parse::<i32>().ok().unwrap_or(0);
        let max_size = if mw > 0 && mh > 0 {
            Some((mw, mh))
        } else {
            None
        };
        let id = self
            .editing_id
            .unwrap_or_else(|| popup_blocker::gen_id("usr"));
        Ok(PopupRule {
            id,
            enabled: true,
            app_name,
            exe_name: exe,
            path_contains,
            display_name,
            window_class,
            title_match,
            position: self.position,
            max_size,
            require_popup_or_topmost: self.require_popup_or_topmost,
            action: self.action,
            hit_count: 0,
            matched_count: 0,
            log_only_count: 0,
            confirmed_count: 0,
            unconfirmed_count: 0,
            last_hit_ts: None,
            source: self.source,
        })
    }
}

#[derive(Clone)]
pub enum DraftField {
    AppName(String),
    ExeName(String),
    PathContains(String),
    DisplayName(String),
    WindowClass(String),
    TitleMode(Option<usize>),
    TitlePattern(String),
    Position(Option<usize>),
    MaxW(String),
    MaxH(String),
    RequirePopup(bool),
    Action(Option<usize>),
}

#[derive(Clone)]
pub enum PopupBlockerMsg {
    Refresh,
    SetSubView(PopupSubView),
    ToggleMaster(bool),
    TogglePauseOneHour,
    ToggleHideUntriggered(bool),
    ToggleGroupExpanded(String),
    ToggleGroupEnabled { app_key: String, on: bool },
    ToggleRuleEnabled { id: String, on: bool },
    DeleteRule(String),
    OpenNewRule,
    OpenEditRule(String),
    CancelDraft,
    EditDraft(DraftField),
    SaveDraft,
    StartPicker,
    PickerDone(Option<PickedWindowInfo>),
    ExportJson,
    ExportPicked(Option<String>),
    ImportJson,
    ImportPicked(Option<String>),
    // Records
    ToggleRecordEnabled(bool),
    SetRetentionDays(Option<usize>),
    SearchRecords(String),
    ToggleRecordCheck { id: String, checked: bool },
    ToggleSelectAllRecords(bool),
    BlockRecord(String),
    BlockSelectedRecords,
    DeleteRecord(String),
    DeleteSelectedRecords,
    ClearAllRecords,
    // Protected whitelist
    ToggleProtectedOpen,
    ProtectedInput(String),
    AddProtectedExe,
    RemoveProtectedExe(String),
}

#[derive(Default)]
pub struct PopupBlockerState {
    loaded: bool,
    sub_view: PopupSubView,
    cfg: PopupConfig,
    rules: Vec<PopupRule>,
    records: Vec<WindowRecord>,
    expanded_groups: HashSet<String>,
    selected_records: HashSet<String>,
    record_search: String,
    draft: Option<RuleDraft>,
    draft_nonce: u64,
    picking: bool,
    protected_open: bool,
    protected_draft: String,
}

impl PopupBlockerState {
    pub fn ensure_loaded(&mut self) {
        if !self.loaded {
            self.reload_from_disk();
            self.loaded = true;
        }
    }

    pub fn reload_from_disk(&mut self) {
        self.cfg = popup_blocker::read_config();
        self.rules = popup_blocker::read_rules();
        self.records = popup_blocker::read_records();
        let valid_ids: HashSet<&str> = self.records.iter().map(|r| r.id.as_str()).collect();
        self.selected_records
            .retain(|id| valid_ids.contains(id.as_str()));
        // Auto-expand groups on first load when list is compact.
        if !self.loaded && self.rules.len() <= 24 {
            for r in &self.rules {
                self.expanded_groups.insert(group_key(&r.app_name));
            }
        }
    }

    fn persist_cfg_and_notify(&self) -> Result<(), String> {
        popup_blocker::save_config(&self.cfg)?;
        crate::reactor::notify_popup_refresh();
        Ok(())
    }

    fn persist_rules_and_notify(&self) -> Result<(), String> {
        popup_blocker::save_rules(&self.rules)?;
        crate::reactor::notify_popup_refresh();
        Ok(())
    }

    fn persist_records_and_notify(&self) -> Result<(), String> {
        popup_blocker::save_records(&self.records)?;
        crate::reactor::notify_popup_refresh();
        Ok(())
    }

    pub fn update(
        &mut self,
        msg: PopupBlockerMsg,
        main_hwnd: isize,
        ctx: &ComponentContext<MainWindow>,
    ) -> (Option<String>, Option<String>) {
        self.ensure_loaded();
        match msg {
            PopupBlockerMsg::Refresh => {
                self.reload_from_disk();
                (None, Some("已刷新弹窗规则与记录".into()))
            }
            PopupBlockerMsg::SetSubView(view) => {
                self.sub_view = view;
                if view == PopupSubView::Records {
                    self.records = popup_blocker::read_records();
                }
                (None, None)
            }
            PopupBlockerMsg::ToggleMaster(on) => {
                if self.cfg.enabled == on {
                    return (None, None);
                }
                self.cfg.enabled = on;
                if on {
                    self.cfg.pause_until_ts = None;
                }
                if let Err(e) = self.persist_cfg_and_notify() {
                    return (Some(e), None);
                }
                (
                    None,
                    Some(if on {
                        "已启用弹窗拦截".into()
                    } else {
                        "已关闭弹窗拦截".into()
                    }),
                )
            }
            PopupBlockerMsg::TogglePauseOneHour => {
                let now = popup_blocker::now_unix_secs();
                let paused = if self.cfg.is_paused(now) {
                    self.cfg.pause_until_ts = None;
                    false
                } else {
                    self.cfg.pause_until_ts = Some(now + 3600);
                    true
                };
                if let Err(e) = self.persist_cfg_and_notify() {
                    return (Some(e), None);
                }
                (
                    None,
                    Some(if paused {
                        "已暂停弹窗拦截 1 小时".into()
                    } else {
                        "已恢复弹窗拦截".into()
                    }),
                )
            }
            PopupBlockerMsg::ToggleHideUntriggered(on) => {
                self.cfg.hide_untriggered = on;
                let _ = popup_blocker::save_config(&self.cfg);
                (None, None)
            }
            PopupBlockerMsg::ToggleGroupExpanded(k) => {
                if !self.expanded_groups.remove(&k) {
                    self.expanded_groups.insert(k);
                }
                (None, None)
            }
            PopupBlockerMsg::ToggleGroupEnabled { app_key, on } => {
                let mut changed = 0usize;
                for r in &mut self.rules {
                    if group_key(&r.app_name) == app_key && r.enabled != on {
                        r.enabled = on;
                        changed += 1;
                    }
                }
                if changed == 0 {
                    return (None, None);
                }
                if let Err(e) = self.persist_rules_and_notify() {
                    return (Some(e), None);
                }
                (
                    None,
                    Some(if on {
                        format!("已开启该软件的 {changed} 条规则")
                    } else {
                        format!("已停用该软件的 {changed} 条规则")
                    }),
                )
            }
            PopupBlockerMsg::ToggleRuleEnabled { id, on } => {
                let Some(r) = self.rules.iter_mut().find(|r| r.id == id) else {
                    return (None, None);
                };
                if r.enabled == on {
                    return (None, None);
                }
                r.enabled = on;
                if let Err(e) = self.persist_rules_and_notify() {
                    return (Some(e), None);
                }
                (None, None)
            }
            PopupBlockerMsg::DeleteRule(id) => {
                let before = self.rules.len();
                self.rules.retain(|r| r.id != id);
                if self.rules.len() == before {
                    return (None, None);
                }
                if self
                    .draft
                    .as_ref()
                    .and_then(|d| d.editing_id.as_deref())
                    == Some(id.as_str())
                {
                    self.draft = None;
                }
                if let Err(e) = self.persist_rules_and_notify() {
                    return (Some(e), None);
                }
                let restored = popup_blocker::restore_hidden_windows_for_rule(&id);
                let msg = if restored > 0 {
                    format!("已删除该规则并恢复 {restored} 个仍存活的隐藏窗口")
                } else {
                    "已删除该拦截规则".into()
                };
                (None, Some(msg))
            }
            PopupBlockerMsg::OpenNewRule => {
                self.sub_view = PopupSubView::Rules;
                self.draft = Some(RuleDraft::blank());
                self.draft_nonce = self.draft_nonce.wrapping_add(1);
                (None, None)
            }
            PopupBlockerMsg::OpenEditRule(id) => {
                if let Some(r) = self.rules.iter().find(|r| r.id == id) {
                    self.sub_view = PopupSubView::Rules;
                    self.draft = Some(RuleDraft::from_rule(r));
                    self.draft_nonce = self.draft_nonce.wrapping_add(1);
                }
                (None, None)
            }
            PopupBlockerMsg::CancelDraft => {
                self.draft = None;
                (None, None)
            }
            PopupBlockerMsg::EditDraft(field) => {
                if let Some(d) = self.draft.as_mut() {
                    match field {
                        DraftField::AppName(s) => d.app_name = s,
                        DraftField::ExeName(s) => d.exe_name = s,
                        DraftField::PathContains(s) => d.path_contains = s,
                        DraftField::DisplayName(s) => d.display_name = s,
                        DraftField::WindowClass(s) => d.window_class = s,
                        DraftField::TitleMode(idx) => {
                            d.title_mode = TitleMatchMode::from_index(idx)
                        }
                        DraftField::TitlePattern(s) => d.title_pattern = s,
                        DraftField::Position(idx) => d.position = PopupPosition::from_index(idx),
                        DraftField::MaxW(s) => d.max_w = s,
                        DraftField::MaxH(s) => d.max_h = s,
                        DraftField::RequirePopup(on) => d.require_popup_or_topmost = on,
                        DraftField::Action(idx) => d.action = RuleAction::from_index(idx),
                    }
                }
                (None, None)
            }
            PopupBlockerMsg::SaveDraft => {
                let Some(draft) = self.draft.clone() else {
                    return (None, None);
                };
                let is_edit = draft.editing_id.is_some();
                let mut rule = match draft.into_rule() {
                    Ok(r) => r,
                    Err(e) => return (Some(e), None),
                };
                let gk = group_key(&rule.app_name);
                if is_edit {
                    if let Some(existing) = self.rules.iter_mut().find(|r| r.id == rule.id) {
                        rule.hit_count = existing.hit_count;
                        rule.matched_count = existing.matched_count;
                        rule.log_only_count = existing.log_only_count;
                        rule.confirmed_count = existing.confirmed_count;
                        rule.unconfirmed_count = existing.unconfirmed_count;
                        rule.last_hit_ts = existing.last_hit_ts;
                        rule.enabled = existing.enabled;
                        *existing = rule;
                    }
                } else {
                    self.rules.push(rule);
                }
                self.expanded_groups.insert(gk);
                if let Err(e) = self.persist_rules_and_notify() {
                    return (Some(e), None);
                }
                self.draft = None;
                (
                    None,
                    Some(if is_edit {
                        "已更新拦截规则".into()
                    } else {
                        "已新增拦截规则".into()
                    }),
                )
            }
            PopupBlockerMsg::StartPicker => {
                if self.picking {
                    return (None, None);
                }
                self.picking = true;
                let done = ctx.completion();
                let started = popup_blocker::start_window_picker(main_hwnd, move |picked| {
                    let _ = done.complete(MainMsg::PopupBlocker(PopupBlockerMsg::PickerDone(
                        picked,
                    )));
                });
                if !started {
                    self.picking = false;
                    return (Some("无法启动截图抓窗覆盖层".into()), None);
                }
                (None, None)
            }
            PopupBlockerMsg::PickerDone(picked) => {
                self.picking = false;
                let Some(info) = picked else {
                    return (None, None);
                };
                if info.is_protected {
                    return (
                        Some(format!("{} 属于受保护进程，不能拦截", info.exe_name)),
                        None,
                    );
                }
                let rule = info.to_rule();
                let (matched, appearances, skips) = popup_blocker::preview_rule_matches(&rule, &self.records);
                let mut new_draft = RuleDraft::from_rule(&rule);
                new_draft.editing_id = None;
                new_draft.source = RuleSource::Picked;
                self.sub_view = PopupSubView::Rules;
                self.draft = Some(new_draft);
                self.draft_nonce = self.draft_nonce.wrapping_add(1);
                let extra = if skips.is_empty() {
                    String::new()
                } else {
                    format!("；提示：{}", skips.join("，"))
                };
                (
                    None,
                    Some(format!(
                        "已捕获 {}（{}），预计匹配 {matched} 条记录 / {appearances} 次出现{extra}，确认后点击保存",
                        info.app_name, info.exe_name
                    )),
                )
            }
            PopupBlockerMsg::ExportJson => {
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let path = win32::pick_save_json_file(
                        "导出弹窗拦截规则",
                        "magicdeck-popup-rules.json",
                    );
                    let _ = done.complete(MainMsg::PopupBlocker(PopupBlockerMsg::ExportPicked(
                        path,
                    )));
                });
                (None, None)
            }
            PopupBlockerMsg::ExportPicked(Some(path)) => {
                match popup_blocker::export_rules_to_file(&PathBuf::from(&path), &self.rules) {
                    Ok(()) => (
                        None,
                        Some(format!("已导出 {} 条规则到 JSON 文件", self.rules.len())),
                    ),
                    Err(e) => (Some(e), None),
                }
            }
            PopupBlockerMsg::ExportPicked(None) => (None, None),
            PopupBlockerMsg::ImportJson => {
                let done = ctx.completion();
                std::thread::spawn(move || {
                    let path = win32::pick_open_json_file("导入弹窗拦截规则");
                    let _ = done.complete(MainMsg::PopupBlocker(PopupBlockerMsg::ImportPicked(
                        path,
                    )));
                });
                (None, None)
            }
            PopupBlockerMsg::ImportPicked(Some(path)) => {
                let incoming = match popup_blocker::import_rules_from_file(&PathBuf::from(&path)) {
                    Ok(v) => v,
                    Err(e) => return (Some(e), None),
                };
                let (added, skipped) = popup_blocker::merge_rules(&mut self.rules, incoming);
                if added > 0 {
                    for r in &self.rules {
                        self.expanded_groups.insert(group_key(&r.app_name));
                    }
                    if let Err(e) = self.persist_rules_and_notify() {
                        return (Some(e), None);
                    }
                }
                (
                    None,
                    Some(format!("已导入 {added} 条规则（跳过重复或受保护 {skipped} 条）")),
                )
            }
            PopupBlockerMsg::ImportPicked(None) => (None, None),
            PopupBlockerMsg::ToggleRecordEnabled(on) => {
                if self.cfg.record_enabled == on {
                    return (None, None);
                }
                self.cfg.record_enabled = on;
                if let Err(e) = self.persist_cfg_and_notify() {
                    return (Some(e), None);
                }
                (
                    None,
                    Some(if on {
                        "已开启窗口记录（仅记录可疑弹窗特征）".into()
                    } else {
                        "已关闭窗口记录".into()
                    }),
                )
            }
            PopupBlockerMsg::SetRetentionDays(idx) => {
                let Some(days) = idx.and_then(|i| RETENTION_DAY_OPTIONS.get(i).copied()) else {
                    return (None, None);
                };
                self.cfg.retention_days = days;
                popup_blocker::prune_records(
                    &mut self.records,
                    days,
                    popup_blocker::now_unix_secs(),
                );
                let _ = self.persist_cfg_and_notify();
                let _ = self.persist_records_and_notify();
                (None, Some(format!("窗口记录保留时间已改为 {days} 天")))
            }
            PopupBlockerMsg::SearchRecords(s) => {
                self.record_search = s;
                (None, None)
            }
            PopupBlockerMsg::ToggleRecordCheck { id, checked } => {
                if checked {
                    self.selected_records.insert(id);
                } else {
                    self.selected_records.remove(&id);
                }
                (None, None)
            }
            PopupBlockerMsg::ToggleSelectAllRecords(checked) => {
                let ids: Vec<String> = self
                    .filtered_records()
                    .into_iter()
                    .map(|r| r.id.clone())
                    .collect();
                if checked {
                    for id in ids {
                        self.selected_records.insert(id);
                    }
                } else {
                    for id in ids {
                        self.selected_records.remove(&id);
                    }
                }
                (None, None)
            }
            PopupBlockerMsg::BlockRecord(id) => {
                let Some(rec) = self.records.iter().find(|r| r.id == id).cloned() else {
                    return (None, None);
                };
                if popup_blocker::is_hard_protected_exe(&rec.exe_name) {
                    return (Some(format!("{} 属于系统关键进程，禁止加入拦截规则", rec.exe_name)), None);
                }
                let draft_rule = rec.to_rule();
                let (matched, appearances, skips) = popup_blocker::preview_rule_matches(&draft_rule, &self.records);
                self.draft = Some(RuleDraft::from_rule(&draft_rule));
                self.draft.as_mut().unwrap().editing_id = None;
                self.draft_nonce = self.draft_nonce.wrapping_add(1);
                self.sub_view = PopupSubView::Rules;
                let extra = if skips.is_empty() {
                    String::new()
                } else {
                    format!("；提示：{}", skips.join("，"))
                };
                (None, Some(format!("已生成草稿（默认隐藏）：预计匹配 {matched} 条记录 / {appearances} 次出现{extra}，确认保存后生效")))
            }
            PopupBlockerMsg::BlockSelectedRecords => {
                let picked: Vec<PopupRule> = self
                    .records
                    .iter()
                    .filter(|r| self.selected_records.contains(&r.id))
                    .map(|r| r.to_rule())
                    .filter(|r| !popup_blocker::is_hard_protected_exe(&r.exe_name))
                    .collect();
                if picked.is_empty() {
                    return (None, Some("未选中可转换的非系统记录".into()));
                }
                let mut total_matched = 0usize;
                let mut total_seen = 0u64;
                let mut warn_generic = 0usize;
                for rule in &picked {
                    let (m, a, skips) = popup_blocker::preview_rule_matches(rule, &self.records);
                    total_matched += m;
                    total_seen = total_seen.saturating_add(a);
                    if !skips.is_empty() {
                        warn_generic += 1;
                    }
                }
                // Route batch conversion through draft preview before enabling; never auto-close.
                let first = picked[0].clone();
                if picked.len() == 1 {
                    let mut draft = RuleDraft::from_rule(&first);
                    draft.editing_id = None;
                    self.draft = Some(draft);
                    self.draft_nonce = self.draft_nonce.wrapping_add(1);
                    self.sub_view = PopupSubView::Rules;
                    self.selected_records.clear();
                    return (None, Some(format!("已生成草稿（默认隐藏）：预计匹配 {total_matched} 条记录 / {total_seen} 次出现，确认保存后生效")));
                }
                let mut safe_rules = Vec::with_capacity(picked.len());
                for mut r in picked {
                    r.enabled = false;
                    r.action = if r.is_safe_to_enforce() { RuleAction::Hide } else { RuleAction::LogOnly };
                    safe_rules.push(r);
                }
                let groups: Vec<String> = safe_rules.iter().map(|r| group_key(&r.app_name)).collect();
                let (added, skipped) = popup_blocker::merge_rules(&mut self.rules, safe_rules);
                for gk in groups {
                    self.expanded_groups.insert(gk);
                }
                self.selected_records.clear();
                if added > 0 {
                    if let Err(e) = self.persist_rules_and_notify() {
                        return (Some(e), None);
                    }
                }
                self.sub_view = PopupSubView::Rules;
                (
                    None,
                    Some(format!(
                        "已创建 {added} 条停用草稿（跳过 {skipped} 条，{warn_generic} 条需补充标题），核对后手动启用"
                    )),
                )
            }
            PopupBlockerMsg::DeleteRecord(id) => {
                self.records.retain(|r| r.id != id);
                self.selected_records.remove(&id);
                if let Err(e) = self.persist_records_and_notify() {
                    return (Some(e), None);
                }
                (None, None)
            }
            PopupBlockerMsg::DeleteSelectedRecords => {
                if self.selected_records.is_empty() {
                    return (None, None);
                }
                let sel = self.selected_records.clone();
                self.records.retain(|r| !sel.contains(&r.id));
                self.selected_records.clear();
                if let Err(e) = self.persist_records_and_notify() {
                    return (Some(e), None);
                }
                (None, Some(format!("已删除 {} 条窗口记录", sel.len())))
            }
            PopupBlockerMsg::ClearAllRecords => {
                self.records.clear();
                self.selected_records.clear();
                if let Err(e) = popup_blocker::clear_records_now() {
                    return (Some(e), None);
                }
                crate::reactor::notify_popup_refresh();
                (None, Some("已清空窗口记录".into()))
            }
            PopupBlockerMsg::ToggleProtectedOpen => {
                self.protected_open = !self.protected_open;
                (None, None)
            }
            PopupBlockerMsg::ProtectedInput(s) => {
                self.protected_draft = s;
                (None, None)
            }
            PopupBlockerMsg::AddProtectedExe => {
                let exe = self.protected_draft.trim().to_lowercase();
                if exe.is_empty() {
                    return (None, None);
                }
                if !self
                    .cfg
                    .user_protected_exes
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&exe))
                {
                    self.cfg.user_protected_exes.push(exe.clone());
                    if let Err(e) = self.persist_cfg_and_notify() {
                        return (Some(e), None);
                    }
                }
                self.protected_draft.clear();
                (None, Some(format!("已将 {exe} 加入保护名单")))
            }
            PopupBlockerMsg::RemoveProtectedExe(exe) => {
                self.cfg
                    .user_protected_exes
                    .retain(|p| !p.eq_ignore_ascii_case(&exe));
                if let Err(e) = self.persist_cfg_and_notify() {
                    return (Some(e), None);
                }
                (None, Some(format!("已移除保护项 {exe}")))
            }
        }
    }

    fn filtered_records(&self) -> Vec<&WindowRecord> {
        let q = self.record_search.trim().to_lowercase();
        self.records
            .iter()
            .filter(|r| {
                if q.is_empty() {
                    true
                } else {
                    r.app_name.to_lowercase().contains(&q)
                        || r.exe_name.to_lowercase().contains(&q)
                        || r.title.to_lowercase().contains(&q)
                        || r.window_class.to_lowercase().contains(&q)
                }
            })
            .collect()
    }

    pub(super) fn render(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> Vec<View> {
        match self.sub_view {
            PopupSubView::Rules => self.render_rules_view(ctx, c),
            PopupSubView::Records => self.render_records_view(ctx, c),
        }
    }

    fn render_header_card(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> View {
        let now = popup_blocker::now_unix_secs();
        let behavior = popup_blocker::PopupBehaviorStatus::from_parts(&self.cfg, &self.rules, now, true);
        let paused = behavior.paused;
        let confirmed_hits: u64 = self.rules.iter().map(|r| r.confirmed_count.max(r.hit_count)).sum();
        let matched_hits: u64 = self.rules.iter().map(|r| r.matched_count).sum();
        let log_only_hits: u64 = self.rules.iter().map(|r| r.log_only_count).sum();
        let unconfirmed_hits: u64 = self.rules.iter().map(|r| r.unconfirmed_count).sum();
        let status_line = format!(
            "{} · 规则 {} 条 · 匹配 {matched_hits} / 仅记录 {log_only_hits} / 已确认 {confirmed_hits} / 未确认 {unconfirmed_hits}",
            behavior.status_label(),
            self.rules.len()
        );

        let top_row: View = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .column_spacing(16.0)
            .children((
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(14.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0)
                    .children((
                        Border::new()
                            .width(42.0)
                            .height(42.0)
                            .corner_radius(10.0)
                            .background(if self.cfg.enabled && !paused {
                                c.accent_soft
                            } else {
                                c.subtle_bg
                            })
                            .content(
                                FontIcon::new()
                                    .glyph("\u{F140}")
                                    .font_size(20.0)
                                    .foreground(if self.cfg.enabled && !paused {
                                        c.accent
                                    } else {
                                        c.secondary
                                    })
                                    .horizontal_alignment(HorizontalAlignment::Center)
                                    .vertical_alignment(VerticalAlignment::Center),
                            ),
                        StackPanel::new()
                            .spacing(2.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .children((
                                TextBlock::new()
                                    .text(format!("{} 项弹窗已启用拦截", behavior.actionable_rule_count))
                                    .font_size(17.0)
                                    .font_weight(FontWeight::SEMI_BOLD),
                                TextBlock::new()
                                    .text(status_line)
                                    .font_size(12.5)
                                    .foreground(c.secondary)
                                    .text_wrapping(TextWrapping::Wrap),
                            )),
                    )),
                hand_wrap(
                    ToggleSwitch::new()
                        .is_on(self.cfg.enabled)
                        .on_content("开启")
                        .off_content("关闭")
                        .min_width(0.0)
                        .on_toggled(ctx.callback(|on: bool| {
                            MainMsg::PopupBlocker(PopupBlockerMsg::ToggleMaster(on))
                        })),
                )
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(1),
            ))
            .into();

        let action_bar: View = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(8.0)
            .children((
                hand_btn_wide(
                    if paused { "恢复拦截" } else { "暂停 1 小时" },
                    paused,
                    true,
                    92.0,
                    ctx.message(MainMsg::PopupBlocker(PopupBlockerMsg::TogglePauseOneHour)),
                ),
                hand_btn_wide(
                    "+ 手动添加",
                    false,
                    true,
                    92.0,
                    ctx.message(MainMsg::PopupBlocker(PopupBlockerMsg::OpenNewRule)),
                ),
                hand_btn_wide(
                    "导入 JSON",
                    false,
                    true,
                    86.0,
                    ctx.message(MainMsg::PopupBlocker(PopupBlockerMsg::ImportJson)),
                ),
                hand_btn_wide(
                    "导出 JSON",
                    false,
                    !self.rules.is_empty(),
                    86.0,
                    ctx.message(MainMsg::PopupBlocker(PopupBlockerMsg::ExportJson)),
                ),
                hand_btn_wide(
                    "刷新",
                    false,
                    true,
                    60.0,
                    ctx.message(MainMsg::PopupBlocker(PopupBlockerMsg::Refresh)),
                ),
            ))
            .into();

        grouped_card_with_dividers(
            vec![
                Border::new()
                    .padding(Thickness::new(18.0, 14.0, 18.0, 14.0))
                    .content(top_row)
                    .into(),
                Border::new()
                    .padding(Thickness::new(18.0, 10.0, 18.0, 10.0))
                    .content(action_bar)
                    .into(),
            ],
            c,
        )
    }

    fn render_rules_view(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> Vec<View> {
        let mut out = vec![self.render_header_card(ctx, c)];

        if let Some(draft) = self.draft.as_ref() {
            out.push(self.render_draft_editor(draft, ctx, c));
        }

        // Group rules by app_name (case-insensitive)
        let mut groups: BTreeMap<String, (String, Vec<&PopupRule>)> = BTreeMap::new();
        for r in &self.rules {
            if self.cfg.hide_untriggered && r.hit_count == 0 {
                continue;
            }
            let gk = group_key(&r.app_name);
            groups
                .entry(gk)
                .or_insert_with(|| (r.app_name.clone(), Vec::new()))
                .1
                .push(r);
        }

        let col_header: View = Border::new()
            .padding(Thickness::new(16.0, 9.0, 16.0, 9.0))
            .background(c.subtle_bg)
            .content(
                Grid::new()
                    .columns([
                        GridLength::Star(1.0),
                        GridLength::Pixel(92.0),
                        GridLength::Pixel(78.0),
                        GridLength::Pixel(164.0),
                    ])
                    .column_spacing(10.0)
                    .children((
                        TextBlock::new()
                            .text("软件弹窗名称")
                            .font_size(12.5)
                            .foreground(c.secondary)
                            .grid_column(0),
                        TextBlock::new()
                            .text("弹窗位置")
                            .font_size(12.5)
                            .foreground(c.secondary)
                            .grid_column(1),
                        TextBlock::new()
                            .text("拦截次数")
                            .font_size(12.5)
                            .foreground(c.secondary)
                            .grid_column(2),
                        TextBlock::new()
                            .text("操作")
                            .font_size(12.5)
                            .foreground(c.secondary)
                            .horizontal_alignment(HorizontalAlignment::Right)
                            .grid_column(3),
                    )),
            )
            .into();

        let mut table_rows: Vec<View> = vec![col_header];

        if groups.is_empty() {
            let empty_msg = if self.rules.is_empty() {
                "还没有任何拦截规则。点击右下角「截图拦截」指认弹窗，或打开「窗口记录」捕获一闪而过的窗口。"
            } else {
                "已开启「隐藏未触发规则」，当前没有产生过拦截命中的规则。"
            };
            table_rows.push(
                Border::new()
                    .padding(Thickness::new(24.0, 32.0, 24.0, 32.0))
                    .content(
                        StackPanel::new()
                            .spacing(6.0)
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .children((
                                FontIcon::new()
                                    .glyph("\u{E71D}")
                                    .font_size(26.0)
                                    .foreground(c.tertiary)
                                    .horizontal_alignment(HorizontalAlignment::Center),
                                TextBlock::new()
                                    .text(empty_msg)
                                    .font_size(13.0)
                                    .foreground(c.secondary)
                                    .text_wrapping(TextWrapping::Wrap)
                                    .horizontal_alignment(HorizontalAlignment::Center),
                            )),
                    )
                    .into(),
            );
        } else {
            for (gk, (app_name, items)) in groups {
                let expanded = self.expanded_groups.contains(&gk);
                let any_on = items.iter().any(|r| r.enabled);
                let group_hits: u64 = items.iter().map(|r| r.hit_count).sum();
                let item_count = items.len();
                let gk_exp = gk.clone();
                let gk_tog = gk.clone();
                let badge_char = app_name
                    .chars()
                    .next()
                    .map(|ch| ch.to_uppercase().to_string())
                    .unwrap_or_else(|| "?".into());

                let group_row: View = Border::new()
                    .padding(Thickness::new(14.0, 10.0, 14.0, 10.0))
                    .content(
                        Grid::new()
                            .columns([
                                GridLength::Star(1.0),
                                GridLength::Pixel(92.0),
                                GridLength::Pixel(78.0),
                                GridLength::Pixel(164.0),
                            ])
                            .column_spacing(10.0)
                            .children((
                                hand_wrap(
                                    Button::new()
                                        .style(ButtonStyle::Subtle)
                                        .horizontal_alignment(HorizontalAlignment::Stretch)
                                        .horizontal_content_alignment(HorizontalAlignment::Left)
                                        .padding(Thickness::new(4.0, 2.0, 4.0, 2.0))
                                        .on_click(ctx.message(MainMsg::PopupBlocker(
                                            PopupBlockerMsg::ToggleGroupExpanded(gk_exp),
                                        )))
                                        .content(
                                            StackPanel::new()
                                                .orientation(Orientation::Horizontal)
                                                .spacing(10.0)
                                                .vertical_alignment(VerticalAlignment::Center)
                                                .children((
                                                    Border::new()
                                                        .width(24.0)
                                                        .height(24.0)
                                                        .corner_radius(6.0)
                                                        .background(if any_on {
                                                            c.accent_soft
                                                        } else {
                                                            c.subtle_bg
                                                        })
                                                        .content(
                                                            TextBlock::new()
                                                                .text(badge_char)
                                                                .font_size(12.0)
                                                                .font_weight(FontWeight::SEMI_BOLD)
                                                                .foreground(if any_on {
                                                                    c.accent
                                                                } else {
                                                                    c.secondary
                                                                })
                                                                .horizontal_alignment(
                                                                    HorizontalAlignment::Center,
                                                                )
                                                                .vertical_alignment(
                                                                    VerticalAlignment::Center,
                                                                ),
                                                        ),
                                                    TextBlock::new()
                                                        .text(app_name)
                                                        .font_size(14.0)
                                                        .font_weight(FontWeight::SEMI_BOLD)
                                                        .vertical_alignment(
                                                            VerticalAlignment::Center,
                                                        ),
                                                )),
                                        ),
                                )
                                .grid_column(0),
                                Border::new().grid_column(1),
                                TextBlock::new()
                                    .text(format!("{group_hits} 次"))
                                    .font_size(12.5)
                                    .foreground(c.secondary)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(2),
                                StackPanel::new()
                                    .orientation(Orientation::Horizontal)
                                    .spacing(8.0)
                                    .horizontal_alignment(HorizontalAlignment::Right)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(3)
                                    .children((
                                        hand_wrap(
                                            ToggleSwitch::new()
                                                .is_on(any_on)
                                                .on_content("")
                                                .off_content("")
                                                .min_width(0.0)
                                                .on_toggled(ctx.callback(move |on: bool| {
                                                    MainMsg::PopupBlocker(
                                                        PopupBlockerMsg::ToggleGroupEnabled {
                                                            app_key: gk_tog.clone(),
                                                            on,
                                                        },
                                                    )
                                                })),
                                        ),
                                        hand_wrap(
                                            Button::new()
                                                .style(ButtonStyle::Subtle)
                                                .min_width(0.0)
                                                .padding(Thickness::new(6.0, 4.0, 6.0, 4.0))
                                                .on_click(ctx.message(MainMsg::PopupBlocker(
                                                    PopupBlockerMsg::ToggleGroupExpanded(
                                                        gk.clone(),
                                                    ),
                                                )))
                                                .content(
                                                    StackPanel::new()
                                                        .orientation(Orientation::Horizontal)
                                                        .spacing(4.0)
                                                        .children((
                                                            TextBlock::new()
                                                                .text(format!("共 {item_count} 项"))
                                                                .font_size(12.0)
                                                                .foreground(c.secondary),
                                                            FontIcon::new()
                                                                .glyph(if expanded {
                                                                    "\u{E70E}"
                                                                } else {
                                                                    "\u{E70D}"
                                                                })
                                                                .font_size(10.0)
                                                                .foreground(c.secondary),
                                                        )),
                                                ),
                                        ),
                                    )),
                            )),
                    )
                    .into();
                table_rows.push(group_row);

                if expanded {
                    for r in items {
                        let id_tog = r.id.clone();
                        let id_edit = r.id.clone();
                        let id_del = r.id.clone();
                        let sub = format!(
                            "{} · {} · {}",
                            r.feature_summary(),
                            r.action.short_label(),
                            r.source.label()
                        );
                        let sub_row: View = Border::new()
                            .padding(Thickness::new(48.0, 8.0, 14.0, 8.0))
                            .content(
                                Grid::new()
                                    .columns([
                                        GridLength::Star(1.0),
                                        GridLength::Pixel(92.0),
                                        GridLength::Pixel(78.0),
                                        GridLength::Pixel(164.0),
                                    ])
                                    .column_spacing(10.0)
                                    .children((
                                        StackPanel::new()
                                            .spacing(1.5)
                                            .vertical_alignment(VerticalAlignment::Center)
                                            .grid_column(0)
                                            .children((
                                                if r.enabled {
                                                    TextBlock::new()
                                                        .text(r.display_name.clone())
                                                        .font_size(13.0)
                                                } else {
                                                    TextBlock::new()
                                                        .text(r.display_name.clone())
                                                        .font_size(13.0)
                                                        .foreground(c.tertiary)
                                                },
                                                TextBlock::new()
                                                    .text(sub)
                                                    .font_size(11.5)
                                                    .foreground(c.tertiary)
                                                    .text_wrapping(TextWrapping::Wrap),
                                            )),
                                        TextBlock::new()
                                            .text(r.position.label())
                                            .font_size(12.5)
                                            .foreground(c.secondary)
                                            .vertical_alignment(VerticalAlignment::Center)
                                            .grid_column(1),
                                        TextBlock::new()
                                            .text(format!("{} 次", r.hit_count))
                                            .font_size(12.5)
                                            .foreground(c.secondary)
                                            .vertical_alignment(VerticalAlignment::Center)
                                            .grid_column(2),
                                        StackPanel::new()
                                            .orientation(Orientation::Horizontal)
                                            .spacing(4.0)
                                            .horizontal_alignment(HorizontalAlignment::Right)
                                            .vertical_alignment(VerticalAlignment::Center)
                                            .grid_column(3)
                                            .children((
                                                hand_wrap(
                                                    ToggleSwitch::new()
                                                        .is_on(r.enabled)
                                                        .on_content("")
                                                        .off_content("")
                                                        .min_width(0.0)
                                                        .on_toggled(ctx.callback(
                                                            move |on: bool| {
                                                                MainMsg::PopupBlocker(
                                                                    PopupBlockerMsg::ToggleRuleEnabled {
                                                                        id: id_tog.clone(),
                                                                        on,
                                                                    },
                                                                )
                                                            },
                                                        )),
                                                ),
                                                hand_wrap(
                                                    Button::new()
                                                        .style(ButtonStyle::Subtle)
                                                        .min_width(0.0)
                                                        .padding(Thickness::new(6.0, 5.0, 6.0, 5.0))
                                                        .on_click(ctx.message(
                                                            MainMsg::PopupBlocker(
                                                                PopupBlockerMsg::OpenEditRule(
                                                                    id_edit,
                                                                ),
                                                            ),
                                                        ))
                                                        .content(
                                                            FontIcon::new()
                                                                .glyph("\u{E70F}")
                                                                .font_size(12.5)
                                                                .foreground(c.secondary),
                                                        ),
                                                ),
                                                hand_wrap(
                                                    Button::new()
                                                        .style(ButtonStyle::Subtle)
                                                        .min_width(0.0)
                                                        .padding(Thickness::new(6.0, 5.0, 6.0, 5.0))
                                                        .on_click(ctx.message(
                                                            MainMsg::PopupBlocker(
                                                                PopupBlockerMsg::DeleteRule(id_del),
                                                            ),
                                                        ))
                                                        .content(
                                                            FontIcon::new()
                                                                .glyph("\u{E74D}")
                                                                .font_size(12.5)
                                                                .foreground(c.secondary),
                                                        ),
                                                ),
                                            )),
                                    )),
                            )
                            .into();
                        table_rows.push(sub_row);
                    }
                }
            }
        }

        out.push(grouped_card_with_dividers(table_rows, c));

        // Bottom bar mirroring screenshot 1: Window Record (left) | Hide untriggered + Screenshot Picker (right)
        let rec_label = if self.records.is_empty() {
            "窗口记录".to_string()
        } else {
            format!("窗口记录 ({})", self.records.len())
        };
        let bottom_bar: View = Border::new()
            .padding(Thickness::new(16.0, 12.0, 16.0, 12.0))
            .content(
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .column_spacing(12.0)
                    .children((
                        Grid::new()
                            .columns([GridLength::Auto, GridLength::Star(1.0)])
                            .column_spacing(10.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0)
                            .children((
                                Border::new().grid_column(0).content(hand_btn_wide(
                                    &rec_label,
                                    false,
                                    true,
                                    96.0,
                                    ctx.message(MainMsg::PopupBlocker(
                                        PopupBlockerMsg::SetSubView(PopupSubView::Records),
                                    )),
                                )),
                                TextBlock::new()
                                    .text("弹窗一闪而过？试试在窗口记录中找到它")
                                    .font_size(12.0)
                                    .foreground(c.secondary)
                                    .text_wrapping(TextWrapping::Wrap)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(1),
                            )),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(14.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1)
                            .children((
                                hand_wrap(
                                    CheckBox::new()
                                        .content("隐藏未触发规则")
                                        .is_checked(Some(self.cfg.hide_untriggered))
                                        .on_is_checked_changed(ctx.callback(
                                            |val: Option<bool>| {
                                                MainMsg::PopupBlocker(
                                                    PopupBlockerMsg::ToggleHideUntriggered(
                                                        val == Some(true),
                                                    ),
                                                )
                                            },
                                        )),
                                ),
                                hand_btn_wide(
                                    if self.picking {
                                        "正在选窗..."
                                    } else {
                                        "截图拦截"
                                    },
                                    true,
                                    !self.picking,
                                    96.0,
                                    ctx.message(MainMsg::PopupBlocker(
                                        PopupBlockerMsg::StartPicker,
                                    )),
                                ),
                            )),
                    )),
            )
            .into();
        out.push(grouped_card(vec![bottom_bar]));

        // Collapsible protected whitelist card
        out.push(self.render_protected_card(ctx, c));

        // Copyright / rule notice
        out.push(
            TextBlock::new()
                .text("说明：MagicDeck 仅内置纯本地规则引擎，不捆绑第三方闭源规则库；支持通过「截图拦截」「窗口记录」或 JSON 导入管理自己的规则。")
                .font_size(12.0)
                .foreground(c.tertiary)
                .text_wrapping(TextWrapping::Wrap)
                .into(),
        );
        out
    }

    fn render_draft_editor(
        &self,
        d: &RuleDraft,
        ctx: &mut ViewContext<MainWindow>,
        c: UiColors,
    ) -> View {
        let title = if d.editing_id.is_some() {
            "编辑拦截规则"
        } else {
            match d.source {
                RuleSource::Picked => "确认截图拦截规则",
                _ => "手动新增拦截规则",
            }
        };
        let nonce = self.draft_nonce;
        let pos_items: Vec<String> = PopupPosition::ALL
            .iter()
            .map(|p| p.label().to_string())
            .collect();
        let mode_items: Vec<String> = TitleMatchMode::ALL
            .iter()
            .map(|m| m.label().to_string())
            .collect();
        let act_items: Vec<String> = RuleAction::ALL
            .iter()
            .map(|a| a.label().to_string())
            .collect();

        let field_label = |s: &str| {
            TextBlock::new()
                .text(s.to_string())
                .font_size(12.0)
                .foreground(c.secondary)
                .vertical_alignment(VerticalAlignment::Center)
        };

        let body = StackPanel::new()
            .spacing(10.0)
            .children((
                TextBlock::new()
                    .text(title)
                    .font_size(14.5)
                    .font_weight(FontWeight::SEMI_BOLD),
                Grid::new()
                    .columns([
                        GridLength::Star(1.0),
                        GridLength::Star(1.0),
                        GridLength::Star(1.0),
                    ])
                    .column_spacing(10.0)
                    .children((
                        StackPanel::new()
                            .spacing(4.0)
                            .grid_column(0)
                            .children((
                                field_label("所属软件分组名"),
                                Grid::new().keyed_children([keyed(
                                    format!("pb-app-{nonce}"),
                                    TextBox::new()
                                        .placeholder_text("例如 金山WPS")
                                        .text(d.app_name.clone())
                                        .on_text_changed(ctx.callback(|s: Rc<str>| {
                                            MainMsg::PopupBlocker(PopupBlockerMsg::EditDraft(
                                                DraftField::AppName(s.to_string()),
                                            ))
                                        })),
                                )]),
                            )),
                        StackPanel::new()
                            .spacing(4.0)
                            .grid_column(1)
                            .children((
                                field_label("目标进程名 (必填)"),
                                Grid::new().keyed_children([keyed(
                                    format!("pb-exe-{nonce}"),
                                    TextBox::new()
                                        .placeholder_text("例如 wps.exe")
                                        .text(d.exe_name.clone())
                                        .on_text_changed(ctx.callback(|s: Rc<str>| {
                                            MainMsg::PopupBlocker(PopupBlockerMsg::EditDraft(
                                                DraftField::ExeName(s.to_string()),
                                            ))
                                        })),
                                )]),
                            )),
                        StackPanel::new()
                            .spacing(4.0)
                            .grid_column(2)
                            .children((
                                field_label("规则展示名称"),
                                Grid::new().keyed_children([keyed(
                                    format!("pb-dn-{nonce}"),
                                    TextBox::new()
                                        .placeholder_text("例如 广告弹窗")
                                        .text(d.display_name.clone())
                                        .on_text_changed(ctx.callback(|s: Rc<str>| {
                                            MainMsg::PopupBlocker(PopupBlockerMsg::EditDraft(
                                                DraftField::DisplayName(s.to_string()),
                                            ))
                                        })),
                                )]),
                            )),
                    )),
                Grid::new()
                    .columns([
                        GridLength::Star(1.0),
                        GridLength::Pixel(138.0),
                        GridLength::Star(1.0),
                    ])
                    .column_spacing(10.0)
                    .children((
                        StackPanel::new()
                            .spacing(4.0)
                            .grid_column(0)
                            .children((
                                field_label("窗口类名（可选，支持 * 通配符）"),
                                Grid::new().keyed_children([keyed(
                                    format!("pb-cls-{nonce}"),
                                    TextBox::new()
                                        .placeholder_text("留空表示不限类名")
                                        .text(d.window_class.clone())
                                        .on_text_changed(ctx.callback(|s: Rc<str>| {
                                            MainMsg::PopupBlocker(PopupBlockerMsg::EditDraft(
                                                DraftField::WindowClass(s.to_string()),
                                            ))
                                        })),
                                )]),
                            )),
                        StackPanel::new()
                            .spacing(4.0)
                            .grid_column(1)
                            .children((
                                field_label("标题匹配方式"),
                                ComboBox::new()
                                    .horizontal_alignment(HorizontalAlignment::Stretch)
                                    .items_source(mode_items)
                                    .selected_index(Some(d.title_mode.to_index()))
                                    .on_selection_changed(ctx.callback(|idx: Option<usize>| {
                                        MainMsg::PopupBlocker(PopupBlockerMsg::EditDraft(
                                            DraftField::TitleMode(idx),
                                        ))
                                    })),
                            )),
                        StackPanel::new()
                            .spacing(4.0)
                            .grid_column(2)
                            .children((
                                field_label("窗口标题关键词（可选）"),
                                Grid::new().keyed_children([keyed(
                                    format!("pb-ttl-{nonce}"),
                                    TextBox::new()
                                        .placeholder_text("留空表示不限标题")
                                        .text(d.title_pattern.clone())
                                        .on_text_changed(ctx.callback(|s: Rc<str>| {
                                            MainMsg::PopupBlocker(PopupBlockerMsg::EditDraft(
                                                DraftField::TitlePattern(s.to_string()),
                                            ))
                                        })),
                                )]),
                            )),
                    )),
                Grid::new()
                    .columns([
                        GridLength::Pixel(138.0),
                        GridLength::Pixel(138.0),
                        GridLength::Pixel(96.0),
                        GridLength::Pixel(96.0),
                        GridLength::Star(1.0),
                    ])
                    .column_spacing(10.0)
                    .children((
                        StackPanel::new()
                            .spacing(4.0)
                            .grid_column(0)
                            .children((
                                field_label("弹窗位置"),
                                ComboBox::new()
                                    .horizontal_alignment(HorizontalAlignment::Stretch)
                                    .items_source(pos_items)
                                    .selected_index(Some(d.position.to_index()))
                                    .on_selection_changed(ctx.callback(|idx: Option<usize>| {
                                        MainMsg::PopupBlocker(PopupBlockerMsg::EditDraft(
                                            DraftField::Position(idx),
                                        ))
                                    })),
                            )),
                        StackPanel::new()
                            .spacing(4.0)
                            .grid_column(1)
                            .children((
                                field_label("拦截动作"),
                                ComboBox::new()
                                    .horizontal_alignment(HorizontalAlignment::Stretch)
                                    .items_source(act_items)
                                    .selected_index(Some(d.action.to_index()))
                                    .on_selection_changed(ctx.callback(|idx: Option<usize>| {
                                        MainMsg::PopupBlocker(PopupBlockerMsg::EditDraft(
                                            DraftField::Action(idx),
                                        ))
                                    })),
                            )),
                        StackPanel::new()
                            .spacing(4.0)
                            .grid_column(2)
                            .children((
                                field_label("最大宽 (px)"),
                                Grid::new().keyed_children([keyed(
                                    format!("pb-mw-{nonce}"),
                                    TextBox::new()
                                        .placeholder_text("不限")
                                        .text(d.max_w.clone())
                                        .on_text_changed(ctx.callback(|s: Rc<str>| {
                                            MainMsg::PopupBlocker(PopupBlockerMsg::EditDraft(
                                                DraftField::MaxW(s.to_string()),
                                            ))
                                        })),
                                )]),
                            )),
                        StackPanel::new()
                            .spacing(4.0)
                            .grid_column(3)
                            .children((
                                field_label("最大高 (px)"),
                                Grid::new().keyed_children([keyed(
                                    format!("pb-mh-{nonce}"),
                                    TextBox::new()
                                        .placeholder_text("不限")
                                        .text(d.max_h.clone())
                                        .on_text_changed(ctx.callback(|s: Rc<str>| {
                                            MainMsg::PopupBlocker(PopupBlockerMsg::EditDraft(
                                                DraftField::MaxH(s.to_string()),
                                            ))
                                        })),
                                )]),
                            )),
                        StackPanel::new()
                            .spacing(4.0)
                            .grid_column(4)
                            .children((
                                field_label("路径包含（可选）"),
                                Grid::new().keyed_children([keyed(
                                    format!("pb-pc-{nonce}"),
                                    TextBox::new()
                                        .placeholder_text("用于区分同名程序")
                                        .text(d.path_contains.clone())
                                        .on_text_changed(ctx.callback(|s: Rc<str>| {
                                            MainMsg::PopupBlocker(PopupBlockerMsg::EditDraft(
                                                DraftField::PathContains(s.to_string()),
                                            ))
                                        })),
                                )]),
                            )),
                    )),
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .children((
                        hand_wrap(
                            CheckBox::new()
                                .content("仅匹配弹窗 / 置顶 / 工具窗 / 无边框样式（推荐，防误关主窗口）")
                                .is_checked(Some(d.require_popup_or_topmost))
                                .on_is_checked_changed(ctx.callback(|val: Option<bool>| {
                                    MainMsg::PopupBlocker(PopupBlockerMsg::EditDraft(
                                        DraftField::RequirePopup(val == Some(true)),
                                    ))
                                })),
                        )
                        .grid_column(0),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(8.0)
                            .grid_column(1)
                            .children((
                                hand_btn_wide(
                                    "取消",
                                    false,
                                    true,
                                    70.0,
                                    ctx.message(MainMsg::PopupBlocker(
                                        PopupBlockerMsg::CancelDraft,
                                    )),
                                ),
                                hand_btn_wide(
                                    "保存规则",
                                    true,
                                    true,
                                    88.0,
                                    ctx.message(MainMsg::PopupBlocker(PopupBlockerMsg::SaveDraft)),
                                ),
                            )),
                    )),
            ));

        grouped_card(vec![Border::new()
            .padding(Thickness::new(18.0, 14.0, 18.0, 14.0))
            .content(body)
            .into()])
    }

    fn render_protected_card(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> View {
        let header: View = hand_wrap(
            Button::new()
                .style(ButtonStyle::Subtle)
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .horizontal_content_alignment(HorizontalAlignment::Stretch)
                .padding(Thickness::new(16.0, 11.0, 16.0, 11.0))
                .on_click(ctx.message(MainMsg::PopupBlocker(
                    PopupBlockerMsg::ToggleProtectedOpen,
                )))
                .content(
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto])
                        .children((
                            TextBlock::new()
                                .text(format!(
                                    "安全保护名单（系统内置 {} 项 + 自定义 {} 项）",
                                    popup_blocker::HARD_PROTECTED_EXES.len(),
                                    self.cfg.user_protected_exes.len()
                                ))
                                .font_size(13.0)
                                .foreground(c.secondary)
                                .grid_column(0),
                            FontIcon::new()
                                .glyph(if self.protected_open {
                                    "\u{E70E}"
                                } else {
                                    "\u{E70D}"
                                })
                                .font_size(11.0)
                                .foreground(c.secondary)
                                .grid_column(1),
                        )),
                ),
        )
        .into();

        if !self.protected_open {
            return grouped_card(vec![header]);
        }

        let mut rows: Vec<View> = vec![header];
        rows.push(
            Border::new()
                .padding(Thickness::new(16.0, 10.0, 16.0, 10.0))
                .content(
                    StackPanel::new()
                        .spacing(8.0)
                        .children((
                            TextBlock::new()
                                .text(format!(
                                    "内置不可拦截：{}",
                                    popup_blocker::HARD_PROTECTED_EXES.join("、")
                                ))
                                .font_size(11.5)
                                .foreground(c.tertiary)
                                .text_wrapping(TextWrapping::Wrap),
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(8.0)
                                .children((
                                    TextBox::new()
                                        .width(220.0)
                                        .placeholder_text("添加自定义保护进程，如 steam.exe")
                                        .text(self.protected_draft.clone())
                                        .on_text_changed(ctx.callback(|s: Rc<str>| {
                                            MainMsg::PopupBlocker(PopupBlockerMsg::ProtectedInput(
                                                s.to_string(),
                                            ))
                                        })),
                                    hand_btn_wide(
                                        "加入保护",
                                        false,
                                        true,
                                        80.0,
                                        ctx.message(MainMsg::PopupBlocker(
                                            PopupBlockerMsg::AddProtectedExe,
                                        )),
                                    ),
                                )),
                        )),
                )
                .into(),
        );
        for exe in &self.cfg.user_protected_exes {
            let exe_del = exe.clone();
            rows.push(
                Border::new()
                    .padding(Thickness::new(16.0, 6.0, 16.0, 6.0))
                    .content(
                        Grid::new()
                            .columns([GridLength::Star(1.0), GridLength::Auto])
                            .children((
                                TextBlock::new()
                                    .text(exe.clone())
                                    .font_size(12.5)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(0),
                                Border::new().grid_column(1).content(hand_btn_wide(
                                    "移除",
                                    false,
                                    true,
                                    58.0,
                                    ctx.message(MainMsg::PopupBlocker(
                                        PopupBlockerMsg::RemoveProtectedExe(exe_del),
                                    )),
                                )),
                            )),
                    )
                    .into(),
            );
        }
        grouped_card_with_dividers(rows, c)
    }

    fn render_records_view(&self, ctx: &mut ViewContext<MainWindow>, c: UiColors) -> Vec<View> {
        let retention_items: Vec<String> = RETENTION_DAY_OPTIONS
            .iter()
            .map(|d| format!("最近 {d} 天"))
            .collect();
        let ret_idx = RETENTION_DAY_OPTIONS
            .iter()
            .position(|&d| d == self.cfg.retention_days)
            .unwrap_or(1);

        let top_bar: View = Border::new()
            .padding(Thickness::new(18.0, 12.0, 18.0, 12.0))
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
                                hand_btn_wide(
                                    "← 返回规则列表",
                                    false,
                                    true,
                                    112.0,
                                    ctx.message(MainMsg::PopupBlocker(
                                        PopupBlockerMsg::SetSubView(PopupSubView::Rules),
                                    )),
                                ),
                                TextBlock::new()
                                    .text("窗口记录")
                                    .font_size(16.0)
                                    .font_weight(FontWeight::SEMI_BOLD)
                                    .vertical_alignment(VerticalAlignment::Center),
                                hand_wrap(
                                    ToggleSwitch::new()
                                        .is_on(self.cfg.record_enabled)
                                        .on_content("记录中")
                                        .off_content("已关闭")
                                        .min_width(0.0)
                                        .on_toggled(ctx.callback(|on: bool| {
                                            MainMsg::PopupBlocker(
                                                PopupBlockerMsg::ToggleRecordEnabled(on),
                                            )
                                        })),
                                ),
                            )),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(8.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1)
                            .children((
                                TextBlock::new()
                                    .text("保留时间")
                                    .font_size(12.5)
                                    .foreground(c.secondary)
                                    .vertical_alignment(VerticalAlignment::Center),
                                ComboBox::new()
                                    .width(116.0)
                                    .items_source(retention_items)
                                    .selected_index(Some(ret_idx))
                                    .on_selection_changed(ctx.callback(|idx: Option<usize>| {
                                        MainMsg::PopupBlocker(PopupBlockerMsg::SetRetentionDays(
                                            idx,
                                        ))
                                    })),
                            )),
                    )),
            )
            .into();

        let filtered = self.filtered_records();
        let all_checked = !filtered.is_empty()
            && filtered
                .iter()
                .all(|r| self.selected_records.contains(&r.id));
        let sel_count = self.selected_records.len();

        let toolbar: View = Border::new()
            .padding(Thickness::new(18.0, 10.0, 18.0, 10.0))
            .content(
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .column_spacing(10.0)
                    .children((
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(8.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0)
                            .children((
                                hand_btn_wide(
                                    "删除所选",
                                    false,
                                    sel_count > 0,
                                    80.0,
                                    ctx.message(MainMsg::PopupBlocker(
                                        PopupBlockerMsg::DeleteSelectedRecords,
                                    )),
                                ),
                                TextBox::new()
                                    .width(230.0)
                                    .placeholder_text("搜索软件名 / 进程 / 类名 / 标题")
                                    .text(self.record_search.clone())
                                    .on_text_changed(ctx.callback(|s: Rc<str>| {
                                        MainMsg::PopupBlocker(PopupBlockerMsg::SearchRecords(
                                            s.to_string(),
                                        ))
                                    })),
                                hand_btn_wide(
                                    "清空全部",
                                    false,
                                    !self.records.is_empty(),
                                    76.0,
                                    ctx.message(MainMsg::PopupBlocker(
                                        PopupBlockerMsg::ClearAllRecords,
                                    )),
                                ),
                                hand_btn_wide(
                                    "刷新",
                                    false,
                                    true,
                                    58.0,
                                    ctx.message(MainMsg::PopupBlocker(PopupBlockerMsg::Refresh)),
                                ),
                            )),
                        Border::new().grid_column(1).content(hand_btn_wide(
                            if sel_count > 0 {
                                format!("拦截 ({sel_count})")
                            } else {
                                "拦截".into()
                            }
                            .as_str(),
                            true,
                            sel_count > 0,
                            86.0,
                            ctx.message(MainMsg::PopupBlocker(
                                PopupBlockerMsg::BlockSelectedRecords,
                            )),
                        )),
                    )),
            )
            .into();

        let header_card = grouped_card_with_dividers(vec![top_bar, toolbar], c);

        let col_header: View = Border::new()
            .padding(Thickness::new(14.0, 9.0, 14.0, 9.0))
            .background(c.subtle_bg)
            .content(
                Grid::new()
                    .columns([
                        GridLength::Pixel(32.0),
                        GridLength::Star(1.0),
                        GridLength::Pixel(86.0),
                        GridLength::Pixel(72.0),
                        GridLength::Pixel(98.0),
                        GridLength::Pixel(116.0),
                    ])
                    .column_spacing(8.0)
                    .children((
                        hand_wrap(
                            CheckBox::new()
                                .min_width(0.0)
                                .width(22.0)
                                .is_checked(Some(all_checked))
                                .on_is_checked_changed(ctx.callback(|val: Option<bool>| {
                                    MainMsg::PopupBlocker(PopupBlockerMsg::ToggleSelectAllRecords(
                                        val == Some(true),
                                    ))
                                })),
                        )
                        .grid_column(0),
                        TextBlock::new()
                            .text("软件弹窗名称")
                            .font_size(12.5)
                            .foreground(c.secondary)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1),
                        TextBlock::new()
                            .text("弹窗位置")
                            .font_size(12.5)
                            .foreground(c.secondary)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(2),
                        TextBlock::new()
                            .text("弹窗次数")
                            .font_size(12.5)
                            .foreground(c.secondary)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(3),
                        TextBlock::new()
                            .text("时间")
                            .font_size(12.5)
                            .foreground(c.secondary)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(4),
                        TextBlock::new()
                            .text("操作")
                            .font_size(12.5)
                            .foreground(c.secondary)
                            .horizontal_alignment(HorizontalAlignment::Right)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(5),
                    )),
            )
            .into();

        let mut rows: Vec<View> = vec![col_header];
        if filtered.is_empty() {
            rows.push(
                Border::new()
                    .padding(Thickness::new(24.0, 42.0, 24.0, 42.0))
                    .content(
                        StackPanel::new()
                            .spacing(8.0)
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .children((
                                FontIcon::new()
                                    .glyph("\u{E7B8}")
                                    .font_size(30.0)
                                    .foreground(c.tertiary)
                                    .horizontal_alignment(HorizontalAlignment::Center),
                                TextBlock::new()
                                    .text(format!(
                                        "只保留最近 {} 天的记录，您可以在上方修改保留的时间",
                                        self.cfg.retention_days
                                    ))
                                    .font_size(13.0)
                                    .foreground(c.secondary)
                                    .horizontal_alignment(HorizontalAlignment::Center),
                                TextBlock::new()
                                    .text(if self.cfg.record_enabled {
                                        "窗口记录已开启：只记录符合弹窗/置顶/无边框特征且小于屏幕 70% 的新窗口。"
                                    } else {
                                        "窗口记录当前处于关闭状态，开启后可捕获一闪而过的弹窗。"
                                    })
                                    .font_size(12.0)
                                    .foreground(c.tertiary)
                                    .horizontal_alignment(HorizontalAlignment::Center),
                            )),
                    )
                    .into(),
            );
        } else {
            let total_filtered = filtered.len();
            let hidden_aux = filtered
                .iter()
                .filter(|r| popup_blocker::is_auxiliary_window_class(&r.window_class, &r.title))
                .count();
            for r in filtered
                .into_iter()
                .filter(|r| !popup_blocker::is_auxiliary_window_class(&r.window_class, &r.title))
                .take(80)
            {
                let checked = self.selected_records.contains(&r.id);
                let id_chk = r.id.clone();
                let id_blk = r.id.clone();
                let id_del = r.id.clone();
                let sub = format!(
                    "{} · {} · 类:{} · {}×{}",
                    r.app_name, r.exe_name, r.window_class, r.width, r.height
                );
                let row: View = Border::new()
                    .padding(Thickness::new(14.0, 8.0, 14.0, 8.0))
                    .content(
                        Grid::new()
                            .columns([
                                GridLength::Pixel(32.0),
                                GridLength::Star(1.0),
                                GridLength::Pixel(86.0),
                                GridLength::Pixel(72.0),
                                GridLength::Pixel(98.0),
                                GridLength::Pixel(116.0),
                            ])
                            .column_spacing(8.0)
                            .children((
                                hand_wrap(
                                    CheckBox::new()
                                        .min_width(0.0)
                                        .width(22.0)
                                        .is_checked(Some(checked))
                                        .on_is_checked_changed(ctx.callback(
                                            move |val: Option<bool>| {
                                                MainMsg::PopupBlocker(
                                                    PopupBlockerMsg::ToggleRecordCheck {
                                                        id: id_chk.clone(),
                                                        checked: val == Some(true),
                                                    },
                                                )
                                            },
                                        )),
                                )
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(0),
                                StackPanel::new()
                                    .spacing(1.5)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(1)
                                    .children((
                                        TextBlock::new()
                                            .text(r.display_title())
                                            .font_size(13.0),
                                        TextBlock::new()
                                            .text(sub)
                                            .font_size(11.5)
                                            .foreground(c.tertiary)
                                            .text_wrapping(TextWrapping::Wrap),
                                    )),
                                TextBlock::new()
                                    .text(r.position.label())
                                    .font_size(12.0)
                                    .foreground(c.secondary)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(2),
                                TextBlock::new()
                                    .text(format!("{} 次", r.count))
                                    .font_size(12.0)
                                    .foreground(c.secondary)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(3),
                                TextBlock::new()
                                    .text(format_ts(r.last_seen_ts))
                                    .font_size(12.0)
                                    .foreground(c.secondary)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(4),
                                StackPanel::new()
                                    .orientation(Orientation::Horizontal)
                                    .spacing(4.0)
                                    .horizontal_alignment(HorizontalAlignment::Right)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(5)
                                    .children((
                                        hand_btn_wide(
                                            "拦截",
                                            false,
                                            true,
                                            52.0,
                                            ctx.message(MainMsg::PopupBlocker(
                                                PopupBlockerMsg::BlockRecord(id_blk),
                                            )),
                                        ),
                                        hand_wrap(
                                            Button::new()
                                                .style(ButtonStyle::Subtle)
                                                .min_width(0.0)
                                                .padding(Thickness::new(6.0, 5.0, 6.0, 5.0))
                                                .on_click(ctx.message(MainMsg::PopupBlocker(
                                                    PopupBlockerMsg::DeleteRecord(id_del),
                                                )))
                                                .content(
                                                    FontIcon::new()
                                                        .glyph("\u{E74D}")
                                                        .font_size(12.5)
                                                        .foreground(c.secondary),
                                                ),
                                        ),
                                    )),
                            )),
                    )
                    .into();
                rows.push(row);
            }
            let shown_non_aux = total_filtered.saturating_sub(hidden_aux).min(80);
            if hidden_aux > 0 || total_filtered.saturating_sub(hidden_aux) > 80 {
                rows.push(
                    Border::new()
                        .padding(Thickness::new(14.0, 10.0, 14.0, 10.0))
                        .content(
                            TextBlock::new()
                                .text(format!(
                                    "当前显示 {shown_non_aux} 条候选窗口（已折叠 {hidden_aux} 条菜单/提示/阴影等辅助层，共 {total_filtered} 条）"
                                ))
                                .font_size(12.0)
                                .foreground(c.tertiary)
                                .text_wrapping(TextWrapping::Wrap),
                        )
                        .into(),
                );
            }
        }

        vec![header_card, grouped_card_with_dividers(rows, c)]
    }
}

fn group_key(app_name: &str) -> String {
    app_name.trim().to_lowercase()
}

fn format_ts(secs: i64) -> String {
    if secs <= 0 {
        return "—".into();
    }
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "—".into())
}
