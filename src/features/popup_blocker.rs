//! Zero-polling Windows desktop popup blocker & window record watcher.
//!
//! Uses `SetWinEventHook(EVENT_OBJECT_SHOW)` on a dedicated thread (`md-popup-blocker`),
//! forwarding candidate top-level `HWND`s over a bounded channel to `md-popup-worker`.
//! Stores configuration, rules, and rolling window records as atomic JSON files under
//! `%LOCALAPPDATA%\MagicDeck\popup_blocker\`.

use crate::maintenance::logger;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_RECORDS: usize = 500;
const MAX_IMPORT_BYTES: usize = 2 * 1024 * 1024;
const MAX_RULES: usize = 2000;
const MIN_POPUP_W: i32 = 40;
const MIN_POPUP_H: i32 = 30;
const FLUSH_INTERVAL_SECS: u64 = 30;
const PID_CACHE_TTL_SECS: u64 = 30;
const PID_CACHE_MAX: usize = 256;

/// System/core processes that must never be blocked or picked as popup targets.
pub const HARD_PROTECTED_EXES: &[&str] = &[
    "explorer.exe",
    "taskmgr.exe",
    "dwm.exe",
    "csrss.exe",
    "winlogon.exe",
    "wininit.exe",
    "lsass.exe",
    "services.exe",
    "svchost.exe",
    "sihost.exe",
    "smss.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "searchhost.exe",
    "searchapp.exe",
    "systemsettings.exe",
    "applicationframehost.exe",
    "textinputhost.exe",
    "ctfmon.exe",
    "consent.exe",
    "shellhost.exe",
    "magicdeck.exe",
];

pub const RETENTION_DAY_OPTIONS: &[u32] = &[1, 3, 7, 14, 30];

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "camelCase")]
pub enum PopupPosition {
    #[default]
    Any,
    BottomRight,
    BottomLeft,
    TopRight,
    TopLeft,
    Center,
}

impl PopupPosition {
    pub const ALL: &[Self] = &[
        Self::Any,
        Self::BottomRight,
        Self::BottomLeft,
        Self::TopRight,
        Self::TopLeft,
        Self::Center,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Any => "任意位置",
            Self::BottomRight => "右下窗口",
            Self::BottomLeft => "左下窗口",
            Self::TopRight => "右上窗口",
            Self::TopLeft => "左上窗口",
            Self::Center => "中间窗口",
        }
    }

    pub fn to_index(self) -> usize {
        Self::ALL.iter().position(|p| *p == self).unwrap_or(0)
    }

    pub fn from_index(idx: Option<usize>) -> Self {
        idx.and_then(|i| Self::ALL.get(i).copied())
            .unwrap_or(Self::Any)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum TitleMatchMode {
    #[default]
    Contains,
    Exact,
    Wildcard,
}

impl TitleMatchMode {
    pub const ALL: &[Self] = &[Self::Contains, Self::Exact, Self::Wildcard];

    pub fn label(self) -> &'static str {
        match self {
            Self::Contains => "包含",
            Self::Exact => "精确",
            Self::Wildcard => "通配符 (* / ?)",
        }
    }

    pub fn to_index(self) -> usize {
        Self::ALL.iter().position(|m| *m == self).unwrap_or(0)
    }

    pub fn from_index(idx: Option<usize>) -> Self {
        idx.and_then(|i| Self::ALL.get(i).copied())
            .unwrap_or(Self::Contains)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TitleMatch {
    pub mode: TitleMatchMode,
    pub pattern: String,
}

impl TitleMatch {
    pub fn matches(&self, title: &str) -> bool {
        let pat = self.pattern.trim();
        if pat.is_empty() {
            return true;
        }
        let pat_l = pat.to_lowercase();
        let title_l = title.to_lowercase();
        match self.mode {
            TitleMatchMode::Contains => title_l.contains(&pat_l),
            TitleMatchMode::Exact => title_l == pat_l,
            TitleMatchMode::Wildcard => wildcard_match(&pat_l, &title_l),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum RuleAction {
    #[default]
    Close,
    Hide,
    LogOnly,
}

impl RuleAction {
    pub const ALL: &[Self] = &[Self::Close, Self::Hide, Self::LogOnly];

    pub fn label(self) -> &'static str {
        match self {
            Self::Close => "关闭窗口",
            Self::Hide => "隐藏窗口",
            Self::LogOnly => "仅记录",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Close => "关闭",
            Self::Hide => "隐藏",
            Self::LogOnly => "仅记录",
        }
    }

    pub fn to_index(self) -> usize {
        Self::ALL.iter().position(|a| *a == self).unwrap_or(0)
    }

    pub fn from_index(idx: Option<usize>) -> Self {
        idx.and_then(|i| Self::ALL.get(i).copied())
            .unwrap_or(Self::Close)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum RuleSource {
    #[default]
    UserManual,
    Picked,
    FromRecord,
    Imported,
}

impl RuleSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::UserManual => "手动",
            Self::Picked => "截图拦截",
            Self::FromRecord => "窗口记录",
            Self::Imported => "导入",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PopupRule {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub app_name: String,
    pub exe_name: String,
    #[serde(default)]
    pub path_contains: Option<String>,
    pub display_name: String,
    #[serde(default)]
    pub window_class: Option<String>,
    #[serde(default)]
    pub title_match: Option<TitleMatch>,
    #[serde(default)]
    pub position: PopupPosition,
    #[serde(default)]
    pub max_size: Option<(i32, i32)>,
    #[serde(default = "default_true")]
    pub require_popup_or_topmost: bool,
    #[serde(default)]
    pub action: RuleAction,
    #[serde(default)]
    pub hit_count: u64,
    #[serde(default)]
    pub last_hit_ts: Option<i64>,
    #[serde(default)]
    pub source: RuleSource,
}

impl PopupRule {
    /// Returns a compact human-readable signature for UI subtitles.
    pub fn feature_summary(&self) -> String {
        let mut parts = Vec::new();
        parts.push(self.exe_name.clone());
        if let Some(cls) = self.window_class.as_deref().filter(|s| !s.is_empty()) {
            parts.push(format!("类:{cls}"));
        }
        if let Some(tm) = self.title_match.as_ref().filter(|t| !t.pattern.trim().is_empty()) {
            parts.push(format!("标题{}:{}", tm.mode.label().split(' ').next().unwrap_or(""), tm.pattern.trim()));
        }
        if let Some((w, h)) = self.max_size {
            parts.push(format!("≤{w}×{h}"));
        }
        if self.require_popup_or_topmost {
            parts.push("弹窗样式".into());
        }
        parts.join(" · ")
    }

    pub fn dedup_key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.exe_name.trim().to_lowercase(),
            self.window_class
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_lowercase(),
            self.title_match
                .as_ref()
                .map(|t| format!("{:?}:{}", t.mode, t.pattern.trim().to_lowercase()))
                .unwrap_or_default(),
            self.position.to_index(),
            self.path_contains
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_lowercase()
        )
    }

    pub fn matches_candidate(&self, c: &WindowCandidate) -> bool {
        if !self.enabled {
            return false;
        }
        if !self.exe_name.trim().eq_ignore_ascii_case(&c.exe_name) {
            return false;
        }
        if let Some(sub) = self.path_contains.as_deref().filter(|s| !s.trim().is_empty()) {
            if !c.full_path.to_lowercase().contains(&sub.trim().to_lowercase()) {
                return false;
            }
        }
        if let Some(cls) = self.window_class.as_deref().filter(|s| !s.trim().is_empty()) {
            let pat = cls.trim().to_lowercase();
            let actual = c.window_class.to_lowercase();
            if pat.contains('*') || pat.contains('?') {
                if !wildcard_match(&pat, &actual) {
                    return false;
                }
            } else if actual != pat {
                return false;
            }
        }
        if let Some(tm) = self.title_match.as_ref().filter(|t| !t.pattern.trim().is_empty()) {
            if !tm.matches(&c.title) {
                return false;
            }
        }
        if self.position != PopupPosition::Any && self.position != c.position {
            return false;
        }
        if let Some((max_w, max_h)) = self.max_size {
            if max_w > 0 && max_h > 0 && (c.width > max_w || c.height > max_h) {
                return false;
            }
        }
        if self.require_popup_or_topmost && !c.has_popup_trait {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WindowRecord {
    pub id: String,
    pub app_name: String,
    pub exe_name: String,
    #[serde(default)]
    pub full_path: String,
    pub window_class: String,
    pub title: String,
    pub position: PopupPosition,
    pub width: i32,
    pub height: i32,
    #[serde(default)]
    pub has_popup_trait: bool,
    #[serde(default)]
    pub count: u64,
    pub first_seen_ts: i64,
    pub last_seen_ts: i64,
}

impl WindowRecord {
    pub fn display_title(&self) -> String {
        let t = self.title.trim();
        if !t.is_empty() {
            t.to_string()
        } else if !self.window_class.is_empty() {
            format!("{} ({})", self.app_name, self.window_class)
        } else {
            format!("{} 弹窗", self.app_name)
        }
    }

    pub fn dedup_key(
        exe_name: &str,
        window_class: &str,
        title: &str,
        position: PopupPosition,
    ) -> String {
        let norm_title = normalize_title_for_dedup(title);
        format!(
            "{}|{}|{}|{}",
            exe_name.trim().to_lowercase(),
            window_class.trim().to_lowercase(),
            norm_title,
            position.to_index()
        )
    }

    pub fn to_rule(&self) -> PopupRule {
        let title_trimmed = self.title.trim();
        let title_match = if title_trimmed.is_empty() {
            None
        } else {
            Some(TitleMatch {
                mode: TitleMatchMode::Contains,
                pattern: truncate_chars(title_trimmed, 48),
            })
        };
        let display_name = if !title_trimmed.is_empty() {
            truncate_chars(title_trimmed, 24)
        } else if !self.window_class.is_empty() {
            truncate_chars(&self.window_class, 24)
        } else {
            "广告弹窗".into()
        };
        PopupRule {
            id: gen_id("rec"),
            enabled: true,
            app_name: self.app_name.clone(),
            exe_name: self.exe_name.clone(),
            path_contains: None,
            display_name,
            window_class: if self.window_class.trim().is_empty() {
                None
            } else {
                Some(self.window_class.clone())
            },
            title_match,
            position: self.position,
            max_size: safe_max_size(self.width, self.height),
            require_popup_or_topmost: self.has_popup_trait,
            action: RuleAction::Close,
            hit_count: 0,
            last_hit_ts: None,
            source: RuleSource::FromRecord,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PopupConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub record_enabled: bool,
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
    #[serde(default)]
    pub hide_untriggered: bool,
    #[serde(default)]
    pub pause_until_ts: Option<i64>,
    #[serde(default)]
    pub user_protected_exes: Vec<String>,
}

impl Default for PopupConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            record_enabled: false,
            retention_days: default_retention_days(),
            hide_untriggered: false,
            pause_until_ts: None,
            user_protected_exes: Vec::new(),
        }
    }
}

impl PopupConfig {
    pub fn is_paused(&self, now_ts: i64) -> bool {
        self.pause_until_ts.is_some_and(|until| until > now_ts)
    }

    pub fn normalized_retention_days(&self) -> u32 {
        match self.retention_days {
            1 => 1,
            2..=4 => 3,
            5..=10 => 7,
            11..=20 => 14,
            _ => 30,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowCandidate {
    pub hwnd: isize,
    pub pid: u32,
    pub exe_name: String,
    pub full_path: String,
    pub app_name: String,
    pub window_class: String,
    pub title: String,
    pub width: i32,
    pub height: i32,
    pub work_width: i32,
    pub work_height: i32,
    pub position: PopupPosition,
    pub has_popup_trait: bool,
    pub is_fullscreen_like: bool,
    pub is_protected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickedWindowInfo {
    pub app_name: String,
    pub exe_name: String,
    pub full_path: String,
    pub window_class: String,
    pub title: String,
    pub position: PopupPosition,
    pub width: i32,
    pub height: i32,
    pub has_popup_trait: bool,
    pub is_protected: bool,
}

impl PickedWindowInfo {
    pub fn to_rule(&self) -> PopupRule {
        let title_trimmed = self.title.trim();
        let display_name = if !title_trimmed.is_empty() {
            truncate_chars(title_trimmed, 24)
        } else if !self.window_class.is_empty() {
            truncate_chars(&self.window_class, 24)
        } else {
            "广告弹窗".into()
        };
        PopupRule {
            id: gen_id("pick"),
            enabled: true,
            app_name: self.app_name.clone(),
            exe_name: self.exe_name.clone(),
            path_contains: None,
            display_name,
            window_class: if self.window_class.trim().is_empty() {
                None
            } else {
                Some(self.window_class.clone())
            },
            title_match: if title_trimmed.is_empty() {
                None
            } else {
                Some(TitleMatch {
                    mode: TitleMatchMode::Contains,
                    pattern: truncate_chars(title_trimmed, 48),
                })
            },
            position: self.position,
            max_size: safe_max_size(self.width, self.height),
            require_popup_or_topmost: self.has_popup_trait,
            action: RuleAction::Close,
            hit_count: 0,
            last_hit_ts: None,
            source: RuleSource::Picked,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuleExportBundle {
    format: String,
    version: u32,
    rules: Vec<PopupRule>,
}

#[derive(Debug, Clone)]
pub struct PopupStatus {
    pub enabled: bool,
    pub paused: bool,
    pub pause_until_ts: Option<i64>,
    pub active_rule_count: usize,
    pub total_rule_count: usize,
    pub total_hits: u64,
    pub record_enabled: bool,
    pub record_count: usize,
}

fn default_true() -> bool {
    true
}

fn default_retention_days() -> u32 {
    3
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

static ID_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn gen_id(prefix: &str) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{ts:x}_{seq}")
}

pub fn safe_max_size(w: i32, h: i32) -> Option<(i32, i32)> {
    if w > 0 && h > 0 {
        let mw = ((w as f64) * 1.25).ceil() as i32;
        let mh = ((h as f64) * 1.25).ceil() as i32;
        Some((mw.max(w + 20), mh.max(h + 20)))
    } else {
        None
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{out}…")
    } else {
        out
    }
}

fn normalize_title_for_dedup(title: &str) -> String {
    let mut out = String::with_capacity(title.len().min(64));
    for ch in title.trim().chars().take(64) {
        if !ch.is_whitespace() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        } else if !out.ends_with(' ') {
            out.push(' ');
        }
    }
    out.trim().to_string()
}

/// Simple glob matcher supporting `*` and `?` (already lowercased inputs).
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

pub fn is_hard_protected_exe(exe_name: &str) -> bool {
    let norm = exe_name.trim().to_lowercase();
    HARD_PROTECTED_EXES.iter().any(|p| *p == norm)
}

pub fn is_protected_exe(exe_name: &str, cfg: &PopupConfig) -> bool {
    let norm = exe_name.trim().to_lowercase();
    if norm.is_empty() || HARD_PROTECTED_EXES.iter().any(|p| *p == norm) {
        return true;
    }
    cfg.user_protected_exes
        .iter()
        .any(|p| p.trim().eq_ignore_ascii_case(&norm))
}

/// Classifies a window rectangle against the monitor work area.
pub fn classify_position(
    win_l: i32,
    win_t: i32,
    win_r: i32,
    win_b: i32,
    work_l: i32,
    work_t: i32,
    work_r: i32,
    work_b: i32,
) -> PopupPosition {
    let work_w = (work_r - work_l).max(1);
    let work_h = (work_b - work_t).max(1);
    let margin_x = (work_w / 14).clamp(48, 120);
    let margin_y = (work_h / 12).clamp(48, 120);

    let near_left = win_l <= work_l + margin_x;
    let near_right = win_r >= work_r - margin_x;
    let near_top = win_t <= work_t + margin_y;
    let near_bottom = win_b >= work_b - margin_y;

    let cx = (win_l + win_r) / 2;
    let cy = (win_t + win_b) / 2;
    let rel_x = (cx - work_l) as f64 / work_w as f64;
    let rel_y = (cy - work_t) as f64 / work_h as f64;

    if (0.30..=0.70).contains(&rel_x) && (0.28..=0.72).contains(&rel_y) {
        return PopupPosition::Center;
    }
    if near_right && near_bottom {
        return PopupPosition::BottomRight;
    }
    if near_left && near_bottom {
        return PopupPosition::BottomLeft;
    }
    if near_right && near_top {
        return PopupPosition::TopRight;
    }
    if near_left && near_top {
        return PopupPosition::TopLeft;
    }
    if rel_x >= 0.5 && rel_y >= 0.5 {
        PopupPosition::BottomRight
    } else if rel_x < 0.5 && rel_y >= 0.5 {
        PopupPosition::BottomLeft
    } else if rel_x >= 0.5 {
        PopupPosition::TopRight
    } else {
        PopupPosition::TopLeft
    }
}

pub fn app_display_name_from_exe(exe_name: &str) -> String {
    let stem = exe_name
        .trim()
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe_name);
    let stem = stem
        .strip_suffix(".exe")
        .or_else(|| stem.strip_suffix(".EXE"))
        .unwrap_or(stem);
    if stem.is_empty() {
        "未知程序".into()
    } else {
        stem.to_string()
    }
}

// ---------------------------------------------------------------------------
// Atomic JSON storage under %LOCALAPPDATA%\MagicDeck\popup_blocker\
// ---------------------------------------------------------------------------

pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("MagicDeck").join("popup_blocker")
}

fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

fn rules_path() -> PathBuf {
    data_dir().join("rules.json")
}

fn records_path() -> PathBuf {
    data_dir().join("records.json")
}

fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| format!("序列化失败: {e}"))?;
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("data.json"),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    {
        let mut f = File::create(&tmp_path).map_err(|e| format!("写入临时文件失败: {e}"))?;
        f.write_all(&bytes)
            .map_err(|e| format!("写入数据失败: {e}"))?;
        f.sync_all().map_err(|e| format!("刷盘失败: {e}"))?;
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        // Fallback when target resists replace on older filesystems
        let _ = fs::remove_file(path);
        fs::rename(&tmp_path, path).map_err(|e2| {
            let _ = fs::remove_file(&tmp_path);
            format!("替换配置失败: {err} / {e2}")
        })?;
    }
    Ok(())
}

fn read_json_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<T>(&bytes).ok())
        .unwrap_or_default()
}

pub fn read_config() -> PopupConfig {
    let mut cfg: PopupConfig = read_json_or_default(&config_path());
    cfg.retention_days = cfg.normalized_retention_days();
    cfg
}

pub fn save_config(cfg: &PopupConfig) -> Result<(), String> {
    let mut out = cfg.clone();
    out.retention_days = out.normalized_retention_days();
    write_json_atomic(&config_path(), &out)
}

pub fn read_rules() -> Vec<PopupRule> {
    read_json_or_default(&rules_path())
}

pub fn save_rules(rules: &[PopupRule]) -> Result<(), String> {
    write_json_atomic(&rules_path(), rules)
}

pub fn read_records() -> Vec<WindowRecord> {
    let mut records: Vec<WindowRecord> = read_json_or_default(&records_path());
    let cfg = read_config();
    prune_records(&mut records, cfg.retention_days, now_unix_secs());
    records
}

pub fn save_records(records: &[WindowRecord]) -> Result<(), String> {
    let cfg = read_config();
    let mut out = records.to_vec();
    prune_records(&mut out, cfg.retention_days, now_unix_secs());
    write_json_atomic(&records_path(), &out)
}

pub fn prune_records(records: &mut Vec<WindowRecord>, retention_days: u32, now_ts: i64) {
    let keep_secs = (retention_days.max(1) as i64) * 86_400;
    let cutoff = now_ts.saturating_sub(keep_secs);
    records.retain(|r| r.last_seen_ts >= cutoff);
    records.sort_by(|a, b| b.last_seen_ts.cmp(&a.last_seen_ts));
    if records.len() > MAX_RECORDS {
        records.truncate(MAX_RECORDS);
    }
}

pub fn record_candidate(records: &mut Vec<WindowRecord>, c: &WindowCandidate, retention_days: u32, now_ts: i64) {
    let key = WindowRecord::dedup_key(&c.exe_name, &c.window_class, &c.title, c.position);
    if let Some(existing) = records.iter_mut().find(|r| {
        WindowRecord::dedup_key(&r.exe_name, &r.window_class, &r.title, r.position) == key
    }) {
        existing.count = existing.count.saturating_add(1);
        existing.last_seen_ts = now_ts;
        existing.width = c.width;
        existing.height = c.height;
        if existing.app_name.is_empty() && !c.app_name.is_empty() {
            existing.app_name = c.app_name.clone();
        }
    } else {
        records.push(WindowRecord {
            id: gen_id("win"),
            app_name: c.app_name.clone(),
            exe_name: c.exe_name.clone(),
            full_path: c.full_path.clone(),
            window_class: c.window_class.clone(),
            title: truncate_chars(c.title.trim(), 120),
            position: c.position,
            width: c.width,
            height: c.height,
            has_popup_trait: c.has_popup_trait,
            count: 1,
            first_seen_ts: now_ts,
            last_seen_ts: now_ts,
        });
    }
    prune_records(records, retention_days, now_ts);
}

pub fn merge_rules(existing: &mut Vec<PopupRule>, incoming: Vec<PopupRule>) -> (usize, usize) {
    let mut added = 0usize;
    let mut skipped = 0usize;
    let mut seen: std::collections::HashSet<String> =
        existing.iter().map(|r| r.dedup_key()).collect();
    for mut rule in incoming {
        if existing.len() >= MAX_RULES {
            skipped += 1;
            continue;
        }
        rule.exe_name = rule.exe_name.trim().to_lowercase();
        if rule.exe_name.is_empty() || is_hard_protected_exe(&rule.exe_name) {
            skipped += 1;
            continue;
        }
        if rule.app_name.trim().is_empty() {
            rule.app_name = app_display_name_from_exe(&rule.exe_name);
        }
        if rule.display_name.trim().is_empty() {
            rule.display_name = "广告弹窗".into();
        }
        let key = rule.dedup_key();
        if !seen.insert(key) {
            skipped += 1;
            continue;
        }
        if rule.id.trim().is_empty() {
            rule.id = gen_id("imp");
        }
        existing.push(rule);
        added += 1;
    }
    (added, skipped)
}

pub fn export_rules_to_file(path: &Path, rules: &[PopupRule]) -> Result<(), String> {
    let bundle = RuleExportBundle {
        format: "magicdeck-popup-rules".into(),
        version: 1,
        rules: rules.to_vec(),
    };
    write_json_atomic(path, &bundle)
}

pub fn import_rules_from_file(path: &Path) -> Result<Vec<PopupRule>, String> {
    let meta = fs::metadata(path).map_err(|e| format!("无法读取文件: {e}"))?;
    if meta.len() as usize > MAX_IMPORT_BYTES {
        return Err("规则文件超过 2 MB 上限".into());
    }
    let bytes = fs::read(path).map_err(|e| format!("读取文件失败: {e}"))?;
    let mut rules = if let Ok(bundle) = serde_json::from_slice::<RuleExportBundle>(&bytes) {
        if bundle.format != "magicdeck-popup-rules" {
            return Err("不支持的规则文件格式".into());
        }
        bundle.rules
    } else if let Ok(list) = serde_json::from_slice::<Vec<PopupRule>>(&bytes) {
        list
    } else {
        return Err("JSON 解析失败，请确认为 MagicDeck 弹窗规则文件".into());
    };
    for r in &mut rules {
        r.source = RuleSource::Imported;
        r.hit_count = 0;
        r.last_hit_ts = None;
        r.id = gen_id("imp");
    }
    Ok(rules)
}

pub fn status_snapshot() -> PopupStatus {
    let cfg = read_config();
    let rules = read_rules();
    let records = read_records();
    let now = now_unix_secs();
    let active_rule_count = rules.iter().filter(|r| r.enabled).count();
    let total_hits = rules.iter().map(|r| r.hit_count).sum();
    PopupStatus {
        enabled: cfg.enabled,
        paused: cfg.is_paused(now),
        pause_until_ts: cfg.pause_until_ts.filter(|&t| t > now),
        active_rule_count,
        total_rule_count: rules.len(),
        total_hits,
        record_enabled: cfg.record_enabled,
        record_count: records.len(),
    }
}

pub fn toggle_master_enabled() -> Result<bool, String> {
    let mut cfg = read_config();
    cfg.enabled = !cfg.enabled;
    if cfg.enabled {
        cfg.pause_until_ts = None;
    }
    save_config(&cfg)?;
    Ok(cfg.enabled)
}

pub fn toggle_pause_one_hour() -> Result<bool, String> {
    let mut cfg = read_config();
    let now = now_unix_secs();
    let now_paused = if cfg.is_paused(now) {
        cfg.pause_until_ts = None;
        false
    } else {
        cfg.pause_until_ts = Some(now + 3600);
        true
    };
    save_config(&cfg)?;
    Ok(now_paused)
}

// ---------------------------------------------------------------------------
// Watcher runtime state (dedicated threads: md-popup-blocker & md-popup-worker)
// ---------------------------------------------------------------------------

static WATCHER_STARTED: AtomicBool = AtomicBool::new(false);
static WATCHER_STOP: AtomicBool = AtomicBool::new(false);
static WATCHER_TID: AtomicU32 = AtomicU32::new(0);
static PICKER_ACTIVE: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct RuntimeCache {
    cfg: PopupConfig,
    rules: Vec<PopupRule>,
    records: Vec<WindowRecord>,
    rules_dirty: bool,
    records_dirty: bool,
    last_flush: Option<Instant>,
    /// Tracks recent hwnd events to avoid spamming record/hit counts for the same flash.
    recent_hwnds: VecDeque<(isize, Instant)>,
    pid_cache: HashMap<u32, (String, String, String, bool, Instant)>,
}

fn runtime_cache() -> &'static Mutex<RuntimeCache> {
    static CACHE: OnceLock<Mutex<RuntimeCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(RuntimeCache::default()))
}

fn worker_tx() -> &'static Mutex<Option<SyncSender<isize>>> {
    static TX: OnceLock<Mutex<Option<SyncSender<isize>>>> = OnceLock::new();
    TX.get_or_init(|| Mutex::new(None))
}

fn reload_runtime_from_disk() {
    let cfg = read_config();
    let mut rules = read_rules();
    let mut records = read_records();
    let mut cache = runtime_cache().lock().unwrap_or_else(|e| e.into_inner());
    // Preserve in-memory dirty hit counts if UI didn't reset them
    if cache.rules_dirty {
        let old_hits: HashMap<String, (u64, Option<i64>)> = cache
            .rules
            .iter()
            .map(|r| (r.id.clone(), (r.hit_count, r.last_hit_ts)))
            .collect();
        for r in &mut rules {
            if let Some(&(h, ts)) = old_hits.get(&r.id) {
                if h > r.hit_count {
                    r.hit_count = h;
                    r.last_hit_ts = ts;
                }
            }
        }
    }
    if cache.records_dirty {
        let now = now_unix_secs();
        let existing_keys: std::collections::HashSet<String> = records
            .iter()
            .map(|r| WindowRecord::dedup_key(&r.exe_name, &r.window_class, &r.title, r.position))
            .collect();
        for r in cache.records.drain(..) {
            let k = WindowRecord::dedup_key(&r.exe_name, &r.window_class, &r.title, r.position);
            if !existing_keys.contains(&k) {
                records.push(r);
            }
        }
        prune_records(&mut records, cfg.retention_days, now);
    }
    cache.cfg = cfg;
    cache.rules = rules;
    cache.records = records;
    cache.pid_cache.clear();
}

fn flush_dirty_if_needed(force: bool) {
    let (rules_to_save, records_to_save) = {
        let mut cache = runtime_cache().lock().unwrap_or_else(|e| e.into_inner());
        let elapsed_ok = cache
            .last_flush
            .map(|t| t.elapsed() >= Duration::from_secs(FLUSH_INTERVAL_SECS))
            .unwrap_or(true);
        if !force && !elapsed_ok {
            return;
        }
        if !cache.rules_dirty && !cache.records_dirty {
            return;
        }
        let rules = if cache.rules_dirty {
            cache.rules_dirty = false;
            Some(cache.rules.clone())
        } else {
            None
        };
        let records = if cache.records_dirty {
            cache.records_dirty = false;
            Some(cache.records.clone())
        } else {
            None
        };
        cache.last_flush = Some(Instant::now());
        (rules, records)
    };
    if let Some(rules) = rules_to_save {
        if let Err(e) = save_rules(&rules) {
            logger::info(&format!("popup_blocker save_rules failed: {e}"));
        }
    }
    if let Some(records) = records_to_save {
        if let Err(e) = save_records(&records) {
            logger::info(&format!("popup_blocker save_records failed: {e}"));
        }
    }
}

/// Returns whether the background hook thread should currently be alive.
pub fn should_run_watcher() -> bool {
    let cfg = read_config();
    if cfg.record_enabled {
        return true;
    }
    if !cfg.enabled || cfg.is_paused(now_unix_secs()) {
        return false;
    }
    let rules = read_rules();
    rules.iter().any(|r| r.enabled)
}

pub fn sync_watcher() {
    reload_runtime_from_disk();
    if should_run_watcher() {
        start_watcher();
    } else {
        stop_watcher();
    }
}

pub fn start_watcher() {
    if WATCHER_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    WATCHER_STOP.store(false, Ordering::SeqCst);
    reload_runtime_from_disk();

    let (tx, rx) = mpsc::sync_channel::<isize>(256);
    if let Ok(mut slot) = worker_tx().lock() {
        *slot = Some(tx);
    }

    let _worker = std::thread::Builder::new()
        .name("md-popup-worker".into())
        .spawn(move || {
            while let Ok(hwnd_raw) = rx.recv() {
                if WATCHER_STOP.load(Ordering::SeqCst) {
                    break;
                }
                if hwnd_raw != 0 {
                    process_candidate_hwnd(hwnd_raw);
                }
                flush_dirty_if_needed(false);
            }
            flush_dirty_if_needed(true);
        });

    let spawned = std::thread::Builder::new()
        .name("md-popup-blocker".into())
        .spawn(|| {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::System::Threading::GetCurrentThreadId;
            use windows::Win32::UI::Accessibility::{
                SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK,
            };
            use windows::Win32::UI::WindowsAndMessaging::{
                DispatchMessageW, GetAncestor, GetMessageW, GetWindowRect, IsWindowVisible,
                PeekMessageW, TranslateMessage, CHILDID_SELF, EVENT_OBJECT_SHOW, GA_ROOT, MSG,
                OBJID_WINDOW, PM_NOREMOVE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
            };

            unsafe extern "system" fn hook_proc(
                _hook: HWINEVENTHOOK,
                event: u32,
                hwnd: HWND,
                id_object: i32,
                id_child: i32,
                _event_thread: u32,
                _event_time: u32,
            ) {
                if event != EVENT_OBJECT_SHOW
                    || id_object != OBJID_WINDOW.0
                    || id_child != CHILDID_SELF as i32
                    || hwnd.0.is_null()
                    || WATCHER_STOP.load(Ordering::Relaxed)
                {
                    return;
                }
                if !IsWindowVisible(hwnd).as_bool() {
                    return;
                }
                if GetAncestor(hwnd, GA_ROOT) != hwnd {
                    return;
                }
                let mut rc = windows::Win32::Foundation::RECT::default();
                if GetWindowRect(hwnd, &mut rc).is_err() {
                    return;
                }
                let w = rc.right - rc.left;
                let h = rc.bottom - rc.top;
                if w < MIN_POPUP_W || h < MIN_POPUP_H {
                    return;
                }
                if let Ok(slot) = worker_tx().lock() {
                    if let Some(tx) = slot.as_ref() {
                        let _ = tx.try_send(hwnd.0 as isize);
                    }
                }
            }

            unsafe {
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                WATCHER_TID.store(GetCurrentThreadId(), Ordering::SeqCst);
                if WATCHER_STOP.load(Ordering::SeqCst) {
                    WATCHER_TID.store(0, Ordering::SeqCst);
                    WATCHER_STARTED.store(false, Ordering::SeqCst);
                    return;
                }
                let hook = SetWinEventHook(
                    EVENT_OBJECT_SHOW,
                    EVENT_OBJECT_SHOW,
                    None,
                    Some(hook_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                );
                if hook.is_invalid() {
                    logger::info("popup_blocker SetWinEventHook failed");
                    WATCHER_TID.store(0, Ordering::SeqCst);
                    WATCHER_STARTED.store(false, Ordering::SeqCst);
                    return;
                }
                while !WATCHER_STOP.load(Ordering::SeqCst)
                    && GetMessageW(&mut msg, None, 0, 0).as_bool()
                {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let _ = UnhookWinEvent(hook);
                WATCHER_TID.store(0, Ordering::SeqCst);
            }
            if let Ok(mut slot) = worker_tx().lock() {
                slot.take();
            }
            flush_dirty_if_needed(true);
            WATCHER_STARTED.store(false, Ordering::SeqCst);
        });

    if spawned.is_err() {
        if let Ok(mut slot) = worker_tx().lock() {
            slot.take();
        }
        WATCHER_STARTED.store(false, Ordering::SeqCst);
    }
}

pub fn stop_watcher() {
    WATCHER_STOP.store(true, Ordering::SeqCst);
    let tid = WATCHER_TID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                tid,
                windows::Win32::UI::WindowsAndMessaging::WM_QUIT,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }
    if let Ok(mut slot) = worker_tx().lock() {
        slot.take();
    }
    flush_dirty_if_needed(true);
}

fn process_candidate_hwnd(hwnd_raw: isize) {
    let now_inst = Instant::now();
    {
        let mut cache = runtime_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache
            .recent_hwnds
            .retain(|(_, t)| now_inst.duration_since(*t) < Duration::from_secs(2));
        if cache.recent_hwnds.iter().any(|(h, _)| *h == hwnd_raw) {
            return;
        }
        cache.recent_hwnds.push_back((hwnd_raw, now_inst));
        if cache.recent_hwnds.len() > 128 {
            cache.recent_hwnds.pop_front();
        }
    }

    let Some(cand) = inspect_hwnd(hwnd_raw) else {
        return;
    };
    if cand.is_protected {
        return;
    }

    let now_ts = now_unix_secs();
    let mut action_to_run: Option<RuleAction> = None;
    {
        let mut cache = runtime_cache().lock().unwrap_or_else(|e| e.into_inner());
        let block_active = cache.cfg.enabled && !cache.cfg.is_paused(now_ts);
        if block_active && !cand.is_fullscreen_like {
            let mut matched = false;
            for rule in &mut cache.rules {
                if rule.matches_candidate(&cand) {
                    rule.hit_count = rule.hit_count.saturating_add(1);
                    rule.last_hit_ts = Some(now_ts);
                    action_to_run = Some(rule.action);
                    matched = true;
                    break;
                }
            }
            if matched {
                cache.rules_dirty = true;
            }
        }
        // Only record suspicious popup-like windows below 70% of the screen work area.
        if cache.cfg.record_enabled && cand.has_popup_trait && !cand.is_fullscreen_like {
            let max_area = (cand.work_width as i64) * (cand.work_height as i64) * 7 / 10;
            let area = (cand.width as i64) * (cand.height as i64);
            if area <= max_area {
                let retention = cache.cfg.retention_days;
                record_candidate(&mut cache.records, &cand, retention, now_ts);
                cache.records_dirty = true;
            }
        }
    }

    if let Some(action) = action_to_run {
        apply_action(cand.hwnd, action);
    }
}

fn apply_action(hwnd_raw: isize, action: RuleAction) {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, ShowWindow, SW_HIDE, WM_CLOSE};
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        match action {
            RuleAction::Close => {
                let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            RuleAction::Hide => {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            RuleAction::LogOnly => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Win32 window inspection & metadata lookup
// ---------------------------------------------------------------------------

fn inspect_hwnd(hwnd_raw: isize) -> Option<WindowCandidate> {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetWindowLongW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
        IsWindow, IsWindowVisible, GWL_EXSTYLE, GWL_STYLE, WS_CAPTION, WS_CHILD, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP, WS_THICKFRAME,
    };

    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        if hwnd.0.is_null() || !IsWindow(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        if (style & WS_CHILD.0) != 0 {
            return None;
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_err() {
            return None;
        }
        let width = rc.right - rc.left;
        let height = rc.bottom - rc.top;
        if width < MIN_POPUP_W || height < MIN_POPUP_H {
            return None;
        }

        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return None;
        }

        let (exe_name, full_path, app_name, is_protected) = resolve_process_meta(pid);
        if exe_name.is_empty() {
            return None;
        }

        let mut cls_buf = [0u16; 128];
        let cls_len = GetClassNameW(hwnd, &mut cls_buf);
        let window_class = String::from_utf16_lossy(&cls_buf[..cls_len as usize]);

        let mut title_buf = [0u16; 256];
        let title_len = GetWindowTextW(hwnd, &mut title_buf);
        let title = String::from_utf16_lossy(&title_buf[..title_len as usize]);

        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (work_l, work_t, work_r, work_b, mon_w, mon_h) = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            (
                mi.rcWork.left,
                mi.rcWork.top,
                mi.rcWork.right,
                mi.rcWork.bottom,
                (mi.rcMonitor.right - mi.rcMonitor.left).max(1),
                (mi.rcMonitor.bottom - mi.rcMonitor.top).max(1),
            )
        } else {
            (0, 0, 1920, 1080, 1920, 1080)
        };
        let work_width = (work_r - work_l).max(1);
        let work_height = (work_b - work_t).max(1);

        let position = classify_position(
            rc.left, rc.top, rc.right, rc.bottom, work_l, work_t, work_r, work_b,
        );
        let is_frameless = (style & WS_CAPTION.0) == 0 && (style & WS_THICKFRAME.0) == 0;
        let has_popup_trait = (style & WS_POPUP.0) != 0
            || (ex_style & WS_EX_TOPMOST.0) != 0
            || (ex_style & WS_EX_TOOLWINDOW.0) != 0
            || is_frameless;
        let is_fullscreen_like = width >= mon_w - 8 && height >= mon_h - 8;

        Some(WindowCandidate {
            hwnd: hwnd_raw,
            pid,
            exe_name,
            full_path,
            app_name,
            window_class,
            title,
            width,
            height,
            work_width,
            work_height,
            position,
            has_popup_trait,
            is_fullscreen_like,
            is_protected,
        })
    }
}

fn resolve_process_meta(pid: u32) -> (String, String, String, bool) {
    let now = Instant::now();
    {
        let cache = runtime_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((exe, path, app, prot, ts)) = cache.pid_cache.get(&pid) {
            if now.duration_since(*ts) < Duration::from_secs(PID_CACHE_TTL_SECS) {
                return (exe.clone(), path.clone(), app.clone(), *prot);
            }
        }
    }

    let full_path = query_process_image_path(pid).unwrap_or_default();
    let exe_name = full_path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_lowercase();
    let app_name = if !full_path.is_empty() {
        read_exe_friendly_name(&full_path).unwrap_or_else(|| app_display_name_from_exe(&exe_name))
    } else {
        app_display_name_from_exe(&exe_name)
    };
    let is_protected = {
        let cache = runtime_cache().lock().unwrap_or_else(|e| e.into_inner());
        is_protected_exe(&exe_name, &cache.cfg)
    };

    if !exe_name.is_empty() {
        let mut cache = runtime_cache().lock().unwrap_or_else(|e| e.into_inner());
        if cache.pid_cache.len() >= PID_CACHE_MAX {
            cache
                .pid_cache
                .retain(|_, (_, _, _, _, ts)| now.duration_since(*ts) < Duration::from_secs(PID_CACHE_TTL_SECS));
            if cache.pid_cache.len() >= PID_CACHE_MAX {
                cache.pid_cache.clear();
            }
        }
        cache.pid_cache.insert(
            pid,
            (
                exe_name.clone(),
                full_path.clone(),
                app_name.clone(),
                is_protected,
                now,
            ),
        );
    }
    (exe_name, full_path, app_name, is_protected)
}

fn query_process_image_path(pid: u32) -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(handle);
        if ok && len > 0 {
            Some(String::from_utf16_lossy(&buf[..len as usize]))
        } else {
            None
        }
    }
}

/// Reads `ProductName` or `FileDescription` from `version.dll` dynamically (no extra crate feature).
fn read_exe_friendly_name(path: &str) -> Option<String> {
    use std::ffi::c_void;
    use windows::core::{s, w, PCWSTR};
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };

    type GetFileVersionInfoSizeWFn = unsafe extern "system" fn(PCWSTR, *mut u32) -> u32;
    type GetFileVersionInfoWFn = unsafe extern "system" fn(PCWSTR, u32, u32, *mut c_void) -> i32;
    type VerQueryValueWFn =
        unsafe extern "system" fn(*const c_void, PCWSTR, *mut *mut c_void, *mut u32) -> i32;

    unsafe {
        let hmod = LoadLibraryExW(w!("version.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let size_fn: GetFileVersionInfoSizeWFn =
            std::mem::transmute(GetProcAddress(hmod, s!("GetFileVersionInfoSizeW"))?);
        let info_fn: GetFileVersionInfoWFn =
            std::mem::transmute(GetProcAddress(hmod, s!("GetFileVersionInfoW"))?);
        let query_fn: VerQueryValueWFn =
            std::mem::transmute(GetProcAddress(hmod, s!("VerQueryValueW"))?);

        let path_w: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let mut handle = 0u32;
        let sz = size_fn(PCWSTR(path_w.as_ptr()), &mut handle);
        if sz == 0 || sz > 2 * 1024 * 1024 {
            return None;
        }
        let mut buf = vec![0u8; sz as usize];
        if info_fn(PCWSTR(path_w.as_ptr()), 0, sz, buf.as_mut_ptr() as *mut c_void) == 0 {
            return None;
        }

        let mut trans_ptr: *mut c_void = std::ptr::null_mut();
        let mut trans_len = 0u32;
        let trans_q: Vec<u16> = "\\VarFileInfo\\Translation\0".encode_utf16().collect();
        let mut lang_cp = vec![(0x0804u16, 0x04B0u16), (0x0409u16, 0x04B0u16)];
        if query_fn(
            buf.as_ptr() as *const c_void,
            PCWSTR(trans_q.as_ptr()),
            &mut trans_ptr,
            &mut trans_len,
        ) != 0
            && !trans_ptr.is_null()
            && trans_len >= 4
        {
            let pair = std::slice::from_raw_parts(trans_ptr as *const u16, 2);
            lang_cp.insert(0, (pair[0], pair[1]));
        }

        for (lang, cp) in lang_cp {
            for field in ["FileDescription", "ProductName"] {
                let q = format!("\\StringFileInfo\\{lang:04x}{cp:04x}\\{field}\0");
                let qw: Vec<u16> = q.encode_utf16().collect();
                let mut val_ptr: *mut c_void = std::ptr::null_mut();
                let mut val_len = 0u32;
                if query_fn(
                    buf.as_ptr() as *const c_void,
                    PCWSTR(qw.as_ptr()),
                    &mut val_ptr,
                    &mut val_len,
                ) != 0
                    && !val_ptr.is_null()
                    && val_len > 1
                {
                    let slice = std::slice::from_raw_parts(val_ptr as *const u16, val_len as usize);
                    let trimmed_len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                    let text = String::from_utf16_lossy(&slice[..trimmed_len])
                        .trim()
                        .to_string();
                    if !text.is_empty() && text.len() <= 64 {
                        return Some(text);
                    }
                }
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Crosshair window picker ("截图拦截") using lightweight Win32 overlays
// ---------------------------------------------------------------------------

pub fn is_picker_active() -> bool {
    PICKER_ACTIVE.load(Ordering::SeqCst)
}

/// Spawns the crosshair overlay on a dedicated thread and invokes `on_done` with
/// `Some(PickedWindowInfo)` on click or `None` on cancel (`Esc` / right-click).
pub fn start_window_picker<F>(main_hwnd: isize, on_done: F) -> bool
where
    F: FnOnce(Option<PickedWindowInfo>) + Send + 'static,
{
    if PICKER_ACTIVE.swap(true, Ordering::SeqCst) {
        return false;
    }
    let res = std::thread::Builder::new()
        .name("md-popup-picker".into())
        .spawn(move || {
            let picked = run_picker_session(main_hwnd);
            PICKER_ACTIVE.store(false, Ordering::SeqCst);
            on_done(picked);
        });
    if res.is_err() {
        PICKER_ACTIVE.store(false, Ordering::SeqCst);
        return false;
    }
    true
}

struct PickerState {
    border_hwnd: isize,
    tip_hwnd: isize,
    hovered: Option<(PickedWindowInfo, windows::Win32::Foundation::RECT)>,
    result: Option<PickedWindowInfo>,
    finished: bool,
    last_raw_hwnd: isize,
}

fn picker_state_slot() -> &'static Mutex<Option<PickerState>> {
    static SLOT: OnceLock<Mutex<Option<PickerState>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn run_picker_session(main_hwnd: isize) -> Option<PickedWindowInfo> {
    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, HWND, RECT};
    use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
        GetSystemMetrics, LoadCursorW, RegisterClassExW, SetForegroundWindow,
        SetLayeredWindowAttributes, SetWindowPos, ShowWindow, TranslateMessage, HWND_TOPMOST,
        IDC_CROSS, LWA_ALPHA, MSG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_RESTORE, SW_SHOW,
        WNDCLASSEXW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    // Hide MagicDeck main window briefly so it doesn't obscure the target popup.
    let main_w = HWND(main_hwnd as *mut _);
    let hid_main = unsafe {
        if !main_w.0.is_null() {
            let _ = ShowWindow(main_w, SW_HIDE);
            std::thread::sleep(Duration::from_millis(120));
            true
        } else {
            false
        }
    };

    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let bg_brush = CreateSolidBrush(COLORREF(0x0018_1818));
        let border_brush = CreateSolidBrush(COLORREF(0x00D4_7800)); // BGR accent blue
        let tip_brush = CreateSolidBrush(COLORREF(0x0024_2424));

        let ov_cls = w!("MagicDeckPopupPickerOverlay");
        let bd_cls = w!("MagicDeckPopupPickerBorder");
        let tp_cls = w!("MagicDeckPopupPickerTip");

        let wc_ov = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(picker_overlay_wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
            hbrBackground: bg_brush,
            lpszClassName: ov_cls,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc_ov);

        let wc_bd = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(picker_passive_wndproc),
            hInstance: hinst.into(),
            hbrBackground: border_brush,
            lpszClassName: bd_cls,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc_bd);

        let wc_tp = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(picker_tip_wndproc),
            hInstance: hinst.into(),
            hbrBackground: tip_brush,
            lpszClassName: tp_cls,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc_tp);

        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);

        let overlay = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            ov_cls,
            w!(""),
            WS_POPUP,
            vx,
            vy,
            vw,
            vh,
            None,
            None,
            hinst,
            None,
        )
        .unwrap_or_default();
        let border = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED,
            bd_cls,
            w!(""),
            WS_POPUP,
            0,
            0,
            10,
            10,
            None,
            None,
            hinst,
            None,
        )
        .unwrap_or_default();
        let tip = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED,
            tp_cls,
            w!(""),
            WS_POPUP,
            vx + 20,
            vy + 20,
            360,
            68,
            None,
            None,
            hinst,
            None,
        )
        .unwrap_or_default();

        if overlay.0.is_null() {
            let _ = DeleteObject(bg_brush);
            let _ = DeleteObject(border_brush);
            let _ = DeleteObject(tip_brush);
            if hid_main {
                let _ = ShowWindow(main_w, SW_SHOW);
                let _ = ShowWindow(main_w, SW_RESTORE);
                let _ = SetForegroundWindow(main_w);
            }
            return None;
        }

        let _ = SetLayeredWindowAttributes(overlay, COLORREF(0), 60, LWA_ALPHA);
        if !border.0.is_null() {
            let _ = SetLayeredWindowAttributes(border, COLORREF(0), 235, LWA_ALPHA);
        }
        if !tip.0.is_null() {
            let _ = SetLayeredWindowAttributes(tip, COLORREF(0), 235, LWA_ALPHA);
        }

        *picker_state_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(PickerState {
            border_hwnd: border.0 as isize,
            tip_hwnd: tip.0 as isize,
            hovered: None,
            result: None,
            finished: false,
            last_raw_hwnd: 0,
        });

        let _ = ShowWindow(overlay, SW_SHOW);
        let _ = SetForegroundWindow(overlay);
        if !tip.0.is_null() {
            let _ = SetWindowPos(tip, HWND_TOPMOST, vx + 20, vy + 20, 360, 68, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }

        let mut pt = windows::Win32::Foundation::POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            update_picker_hover(pt.x, pt.y);
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let result = picker_state_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .and_then(|s| s.result);

        let _ = DestroyWindow(tip);
        let _ = DestroyWindow(border);
        let _ = DestroyWindow(overlay);
        let _ = DeleteObject(bg_brush);
        let _ = DeleteObject(border_brush);
        let _ = DeleteObject(tip_brush);

        if hid_main {
            let _ = ShowWindow(main_w, SW_SHOW);
            let _ = ShowWindow(main_w, SW_RESTORE);
            let _ = SetForegroundWindow(main_w);
        }

        // Guarantee unused import warning stays away
        let _ = RECT::default();
        result
    }
}

unsafe extern "system" fn picker_passive_wndproc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe extern "system" fn picker_tip_wndproc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, CreatePen, DeleteObject, DrawTextW, EndPaint, Rectangle,
        SelectObject, SetBkMode, SetTextColor, DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE,
        DT_VCENTER, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{DefWindowProcW, WM_PAINT};

    if msg == WM_PAINT {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = windows::Win32::Foundation::RECT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);

        let pen = CreatePen(PS_SOLID, 1, COLORREF(0x0055_5555));
        let old_pen = SelectObject(hdc, pen);
        let old_brush = SelectObject(
            hdc,
            windows::Win32::Graphics::Gdi::GetStockObject(
                windows::Win32::Graphics::Gdi::NULL_BRUSH,
            ),
        );
        let _ = Rectangle(hdc, rc.left, rc.top, rc.right, rc.bottom);
        let _ = SelectObject(hdc, old_brush);
        let _ = SelectObject(hdc, old_pen);
        let _ = DeleteObject(pen);

        let (line1, line2, is_prot) = {
            let guard = picker_state_slot().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(info) = guard.as_ref().and_then(|s| s.hovered.as_ref()).map(|(i, _)| i) {
                let l1 = if info.is_protected {
                    format!("[受保护不可拦截] {} ({})", info.app_name, info.exe_name)
                } else {
                    format!("{} ({}) · {}", info.app_name, info.exe_name, info.position.label())
                };
                let title = if info.title.trim().is_empty() {
                    "(无标题)"
                } else {
                    info.title.trim()
                };
                let l2 = format!(
                    "类: {} · {}×{} · {}",
                    info.window_class, info.width, info.height, title
                );
                (l1, l2, info.is_protected)
            } else {
                (
                    "移动鼠标到目标弹窗上 · 左键锁定".to_string(),
                    "右键或 Esc 取消截图拦截".to_string(),
                    false,
                )
            }
        };

        let _ = SetBkMode(hdc, TRANSPARENT);
        let font_name: Vec<u16> = "Microsoft YaHei UI\0".encode_utf16().collect();
        let font = CreateFontW(
            -13,
            0,
            0,
            0,
            600,
            0,
            0,
            0,
            1,
            0,
            0,
            5,
            0,
            windows::core::PCWSTR(font_name.as_ptr()),
        );
        let font2 = CreateFontW(
            -12,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            1,
            0,
            0,
            5,
            0,
            windows::core::PCWSTR(font_name.as_ptr()),
        );
        let old_f = SelectObject(hdc, font);
        let _ = SetTextColor(
            hdc,
            if is_prot {
                COLORREF(0x0066_66FF)
            } else {
                COLORREF(0x00FF_FFFF)
            },
        );
        let mut r1 = windows::Win32::Foundation::RECT {
            left: 12,
            top: 8,
            right: rc.right - 12,
            bottom: 34,
        };
        let mut w1: Vec<u16> = line1.encode_utf16().collect();
        let _ = DrawTextW(hdc, &mut w1, &mut r1, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);

        let _ = SelectObject(hdc, font2);
        let _ = SetTextColor(hdc, COLORREF(0x00CC_CCCC));
        let mut r2 = windows::Win32::Foundation::RECT {
            left: 12,
            top: 34,
            right: rc.right - 12,
            bottom: 60,
        };
        let mut w2: Vec<u16> = line2.encode_utf16().collect();
        let _ = DrawTextW(hdc, &mut w2, &mut r2, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);

        let _ = SelectObject(hdc, old_f);
        let _ = DeleteObject(font);
        let _ = DeleteObject(font2);
        let _ = EndPaint(hwnd, &ps);
        return windows::Win32::Foundation::LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe extern "system" fn picker_overlay_wndproc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, GetCursorPos, PostQuitMessage, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MOUSEMOVE,
        WM_RBUTTONDOWN, WM_RBUTTONUP,
    };

    match msg {
        WM_MOUSEMOVE => {
            let mut pt = windows::Win32::Foundation::POINT::default();
            if GetCursorPos(&mut pt).is_ok() {
                update_picker_hover(pt.x, pt.y);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let should_quit = {
                let mut guard = picker_state_slot().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(st) = guard.as_mut() {
                    if let Some((info, _)) = st.hovered.as_ref() {
                        if !info.is_protected {
                            st.result = Some(info.clone());
                            st.finished = true;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    true
                }
            };
            if should_quit {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_RBUTTONDOWN | WM_RBUTTONUP => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 == 0x1B /* VK_ESCAPE */ {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn find_top_window_at(px: i32, py: i32) -> Option<(isize, windows::Win32::Foundation::RECT)> {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    };

    struct Ctx {
        px: i32,
        py: i32,
        self_pid: u32,
        hit: Option<(isize, RECT)>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx);
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == ctx.self_pid {
            return BOOL(1);
        }
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return BOOL(1);
        }
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_err() {
            return BOOL(1);
        }
        let w = rc.right - rc.left;
        let h = rc.bottom - rc.top;
        if w < 30 || h < 20 {
            return BOOL(1);
        }
        if ctx.px >= rc.left && ctx.px <= rc.right && ctx.py >= rc.top && ctx.py <= rc.bottom {
            ctx.hit = Some((hwnd.0 as isize, rc));
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut ctx = Ctx {
        px,
        py,
        self_pid: std::process::id(),
        hit: None,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.hit
}

fn update_picker_hover(px: i32, py: i32) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        CombineRgn, CreateRectRgn, DeleteObject, InvalidateRect, SetWindowRgn, RGN_DIFF,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SetWindowPos, ShowWindow, HWND_TOPMOST, SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_SHOWWINDOW,
        SW_HIDE,
    };

    let hit = find_top_window_at(px, py);
    let (border_hwnd, tip_hwnd, changed_rc, changed_tip) = {
        let mut guard = picker_state_slot().lock().unwrap_or_else(|e| e.into_inner());
        let Some(st) = guard.as_mut() else {
            return;
        };
        let raw = hit.as_ref().map(|(h, _)| *h).unwrap_or(0);
        if raw != st.last_raw_hwnd {
            st.last_raw_hwnd = raw;
            st.hovered = hit.and_then(|(h, rc)| {
                let c = inspect_hwnd(h)?;
                Some((
                    PickedWindowInfo {
                        app_name: c.app_name,
                        exe_name: c.exe_name,
                        full_path: c.full_path,
                        window_class: c.window_class,
                        title: c.title,
                        position: c.position,
                        width: c.width,
                        height: c.height,
                        has_popup_trait: c.has_popup_trait,
                        is_protected: c.is_protected,
                    },
                    rc,
                ))
            });
            (
                st.border_hwnd,
                st.tip_hwnd,
                st.hovered.as_ref().map(|(_, r)| *r),
                true,
            )
        } else {
            (st.border_hwnd, st.tip_hwnd, None, false)
        }
    };

    unsafe {
        if changed_tip {
            let bw = HWND(border_hwnd as *mut _);
            if !bw.0.is_null() {
                if let Some(rc) = changed_rc {
                    let w = (rc.right - rc.left).max(6);
                    let h = (rc.bottom - rc.top).max(6);
                    let outer = CreateRectRgn(0, 0, w, h);
                    let inner = CreateRectRgn(3, 3, (w - 3).max(3), (h - 3).max(3));
                    let _ = CombineRgn(outer, outer, inner, RGN_DIFF);
                    let _ = DeleteObject(inner);
                    let _ = SetWindowRgn(bw, outer, true);
                    let _ = SetWindowPos(bw, HWND_TOPMOST, rc.left, rc.top, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
                } else {
                    let _ = ShowWindow(bw, SW_HIDE);
                }
            }
        }
        let tw = HWND(tip_hwnd as *mut _);
        if !tw.0.is_null() {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(360);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(68);
            let tip_w = 360;
            let tip_h = 68;
            let tx = if px + 18 + tip_w > vx + vw {
                (px - 18 - tip_w).max(vx + 4)
            } else {
                px + 18
            };
            let ty = if py + 18 + tip_h > vy + vh {
                (py - 18 - tip_h).max(vy + 4)
            } else {
                py + 18
            };
            let _ = SetWindowPos(tw, HWND_TOPMOST, tx, ty, tip_w, tip_h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            if changed_tip {
                let _ = InvalidateRect(tw, None, true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_matching_covers_edges() {
        assert!(wildcard_match("广告*", "广告弹窗 2026"));
        assert!(wildcard_match("*推荐?", "软件推荐1"));
        assert!(!wildcard_match("*推荐?", "软件推荐12"));
        assert!(wildcard_match("wps*", "wpspdf"));
        assert!(wildcard_match("****", "anything"));
    }

    #[test]
    fn position_classification_uses_work_area() {
        // 1920x1032 work area (taskbar bottom)
        assert_eq!(
            classify_position(1560, 760, 1916, 1028, 0, 0, 1920, 1032),
            PopupPosition::BottomRight
        );
        assert_eq!(
            classify_position(660, 316, 1260, 716, 0, 0, 1920, 1032),
            PopupPosition::Center
        );
        assert_eq!(
            classify_position(8, 8, 320, 220, 0, 0, 1920, 1032),
            PopupPosition::TopLeft
        );
        assert_eq!(
            classify_position(8, 780, 320, 1020, 0, 0, 1920, 1032),
            PopupPosition::BottomLeft
        );
        assert_eq!(
            classify_position(1600, 12, 1910, 240, 0, 0, 1920, 1032),
            PopupPosition::TopRight
        );
    }

    #[test]
    fn protected_whitelist_blocks_core_windows() {
        let cfg = PopupConfig {
            user_protected_exes: vec!["MySafeApp.exe".into()],
            ..Default::default()
        };
        assert!(is_protected_exe("explorer.exe", &cfg));
        assert!(is_protected_exe("MagicDeck.EXE", &cfg));
        assert!(is_protected_exe("mysafeapp.exe", &cfg));
        assert!(!is_protected_exe("wps.exe", &cfg));
    }

    #[test]
    fn rule_matching_enforces_size_style_and_title() {
        let rule = PopupRule {
            id: "r1".into(),
            enabled: true,
            app_name: "WPS".into(),
            exe_name: "wps.exe".into(),
            path_contains: None,
            display_name: "红包".into(),
            window_class: Some("QWidget*".into()),
            title_match: Some(TitleMatch {
                mode: TitleMatchMode::Contains,
                pattern: "红包".into(),
            }),
            position: PopupPosition::BottomRight,
            max_size: Some((500, 400)),
            require_popup_or_topmost: true,
            action: RuleAction::Close,
            hit_count: 0,
            last_hit_ts: None,
            source: RuleSource::UserManual,
        };
        let mut cand = WindowCandidate {
            hwnd: 1,
            pid: 42,
            exe_name: "wps.exe".into(),
            full_path: "C:\\wps\\wps.exe".into(),
            app_name: "WPS".into(),
            window_class: "QWidgetPopup".into(),
            title: "领取红包".into(),
            width: 320,
            height: 240,
            work_width: 1920,
            work_height: 1032,
            position: PopupPosition::BottomRight,
            has_popup_trait: true,
            is_fullscreen_like: false,
            is_protected: false,
        };
        assert!(rule.matches_candidate(&cand));

        // Main window larger than max_size must not match.
        cand.width = 1280;
        cand.height = 800;
        assert!(!rule.matches_candidate(&cand));

        // Non-popup regular window must not match when require_popup_or_topmost is true.
        cand.width = 320;
        cand.height = 240;
        cand.has_popup_trait = false;
        assert!(!rule.matches_candidate(&cand));
    }

    #[test]
    fn record_dedup_prune_and_rule_merge_work() {
        let mut recs = Vec::new();
        let cand = WindowCandidate {
            hwnd: 10,
            pid: 99,
            exe_name: "demo.exe".into(),
            full_path: "D:\\demo.exe".into(),
            app_name: "Demo".into(),
            window_class: "DemoPop".into(),
            title: "限时优惠".into(),
            width: 300,
            height: 200,
            work_width: 1920,
            work_height: 1080,
            position: PopupPosition::BottomRight,
            has_popup_trait: true,
            is_fullscreen_like: false,
            is_protected: false,
        };
        record_candidate(&mut recs, &cand, 3, 100_000);
        record_candidate(&mut recs, &cand, 3, 100_050);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].count, 2);
        assert_eq!(recs[0].last_seen_ts, 100_050);

        prune_records(&mut recs, 3, 100_050 + 4 * 86_400);
        assert!(recs.is_empty());

        let mut rules = Vec::new();
        let r_ok = WindowCandidate {
            title: "广告".into(),
            ..cand.clone()
        };
        record_candidate(&mut recs, &r_ok, 3, 200_000);
        let generated = recs[0].to_rule();
        assert_eq!(generated.max_size, safe_max_size(300, 200));
        let mut prot = generated.clone();
        prot.exe_name = "explorer.exe".into();
        let (added, skipped) = merge_rules(&mut rules, vec![generated.clone(), generated, prot]);
        assert_eq!(added, 1);
        assert_eq!(skipped, 2);
    }

    #[test]
    fn json_roundtrip_and_export_bundle_parse() {
        let dir = std::env::temp_dir().join(format!("md_popup_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("rules.json");
        let r = PopupRule {
            id: "test_1".into(),
            enabled: true,
            app_name: "Demo".into(),
            exe_name: "demo.exe".into(),
            path_contains: None,
            display_name: "弹窗测试".into(),
            window_class: Some("PopCls".into()),
            title_match: Some(TitleMatch {
                mode: TitleMatchMode::Wildcard,
                pattern: "*广告*".into(),
            }),
            position: PopupPosition::BottomRight,
            max_size: Some((400, 300)),
            require_popup_or_topmost: true,
            action: RuleAction::Hide,
            hit_count: 7,
            last_hit_ts: Some(12345),
            source: RuleSource::UserManual,
        };
        export_rules_to_file(&p, &[r]).unwrap();
        let loaded = import_rules_from_file(&p).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].action, RuleAction::Hide);
        assert_eq!(loaded[0].source, RuleSource::Imported);
        assert_eq!(loaded[0].hit_count, 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
