use crate::features::{display, game_tuning, performance_mode, power_tuning};
mod exit_watch;
mod overrides;

use crate::maintenance::logger;
use crate::native::registry::{self, H_SUPER_KEY};
use exit_watch::{arm_game_exit_watch, disarm_game_exit_watch, process_creation_time};
use overrides::RecoveryJournal;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const GAME_MODE_CFG_KEY: &str = "GameMode.Config";
const GAME_MODE_PROFILES_KEY: &str = "GameMode.Profiles";
const GAME_MODE_HISTORY_KEY: &str = "GameMode.History";
const GAME_MODE_HUD_HISTORY_KEY: &str = "GameMode.HudHistory";
const GAME_MODE_SESSIONS_KEY: &str = "GameMode.Sessions";
const GAME_MODE_LIVE_KEY: &str = "GameMode.LiveStatus";
const GAME_MODE_RECOVERY_JOURNAL_KEY: &str = "GameMode.RecoveryJournal";
const GAME_SETTINGS_MUTEX: &str = r"Local\MagicDeckGameSettings";
const MAX_HISTORY_ENTRIES: usize = 50;
const MAX_SESSION_RECORDS: usize = 20;

pub const PRESET_PROFILE_3A: &str = "preset_3a";
pub const PRESET_PROFILE_ESPORTS: &str = "preset_esports";
pub const PRESET_PROFILE_QUIET: &str = "preset_quiet";

fn default_profile_id() -> String {
    PRESET_PROFILE_3A.to_string()
}

fn default_true() -> bool {
    true
}

fn default_perf_mode() -> String {
    if performance_mode::is_hunter_supported() {
        "Hunter".into()
    } else {
        "Performance".into()
    }
}

fn default_grace_secs() -> u32 {
    4
}

fn default_hud_refresh_ms() -> u32 {
    1000
}

fn default_hud_opacity() -> u8 {
    72
}

fn default_hud_font_family() -> String {
    "Segoe UI Variable Text".into()
}

fn default_hud_font_size() -> u8 {
    12
}

pub const HUD_REFRESH_OPTIONS: &[(u32, &str)] = &[
    (250, "250 ms（高响应）"),
    (500, "500 ms（流畅）"),
    (1000, "1000 ms（默认 · 1 秒）"),
    (2000, "2000 ms（低开销）"),
];

pub const HUD_FONT_OPTIONS: &[(&str, &str)] = &[
    ("Segoe UI Variable Text", "Segoe UI Variable（默认）"),
    ("Microsoft YaHei UI", "微软雅黑 UI"),
    ("Bahnschrift", "Bahnschrift（紧凑工程）"),
    ("Cascadia Mono", "Cascadia Mono（等宽）"),
    ("Consolas", "Consolas（经典等宽）"),
];

pub fn normalize_hud_refresh_ms(ms: u32) -> u32 {
    if ms <= 375 {
        250
    } else if ms <= 750 {
        500
    } else if ms <= 1500 {
        1000
    } else {
        2000
    }
}

fn default_temp_warn_c() -> u32 {
    85
}

fn default_temp_hot_c() -> u32 {
    95
}

fn default_fps_warn_fps() -> u32 {
    60
}

fn default_fps_crit_fps() -> u32 {
    30
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum ProcessPolicy {
    /// Switch to performance/Hunter mode, optionally refresh/turbo, show HUD & attach ETW.
    #[default]
    Game,
    /// Only show top HUD / attach ETW without changing hardware performance mode.
    HudOnly,
    /// Only switch hardware performance mode without HUD or ETW.
    PerfOnly,
    /// Explicitly ignored: never trigger Game Mode, HUD, or ETW.
    Ignore,
}

impl ProcessPolicy {
    pub fn label(self) -> &'static str {
        match self {
            Self::Game => "完整接管",
            Self::HudOnly => "仅监控显条",
            Self::PerfOnly => "仅切模式",
            Self::Ignore => "黑名单",
        }
    }

    pub fn wants_perf(self) -> bool {
        matches!(self, Self::Game | Self::PerfOnly)
    }

    pub fn wants_hud(self) -> bool {
        matches!(self, Self::Game | Self::HudOnly)
    }

    pub fn cycle(self) -> Self {
        match self {
            Self::Game => Self::HudOnly,
            Self::HudOnly => Self::PerfOnly,
            Self::PerfOnly => Self::Ignore,
            Self::Ignore => Self::Game,
        }
    }

    pub fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Game,
            1 => Self::HudOnly,
            2 => Self::PerfOnly,
            3 => Self::Ignore,
            _ => Self::Game,
        }
    }

    pub fn to_index(self) -> usize {
        match self {
            Self::Game => 0,
            Self::HudOnly => 1,
            Self::PerfOnly => 2,
            Self::Ignore => 3,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HudItemConfig {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HudSectionConfig {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub items: Vec<HudItemConfig>,
}

const HUD_LAYOUT_SPEC: &[(&str, &str, &[(&str, &str, bool)])] = &[
    (
        "fps",
        "帧率区",
        &[
            ("fps", "FPS 帧率", true),
            ("low1", "1% Low", true),
            ("ft", "帧时间", false),
        ],
    ),
    (
        "cpu",
        "CPU 区",
        &[
            ("temp", "温度", true),
            ("load", "占用率", true),
            ("freq", "频率", true),
            ("power", "功耗", true),
            ("volt", "核心电压", true),
        ],
    ),
    (
        "gpu",
        "GPU 区",
        &[
            ("temp", "温度", true),
            ("load", "占用率", true),
            ("freq", "核心频率", true),
            ("power", "功耗", true),
        ],
    ),
    (
        "vram",
        "显存区",
        &[
            ("used", "显存占用", true),
            ("temp", "显存温度", false),
            ("freq", "显存频率", true),
        ],
    ),
    (
        "sys",
        "系统区",
        &[
            ("ram_pct", "内存百分比", true),
            ("ram_used", "内存具体占用", true),
            ("clock", "当前时间", true),
        ],
    ),
];

pub fn hud_section_label(section_id: &str) -> &'static str {
    HUD_LAYOUT_SPEC
        .iter()
        .find(|&&(id, _, _)| id == section_id)
        .map(|&(_, label, _)| label)
        .unwrap_or("其他")
}

pub fn hud_item_label(section_id: &str, item_id: &str) -> &'static str {
    HUD_LAYOUT_SPEC
        .iter()
        .find(|&&(id, _, _)| id == section_id)
        .and_then(|&(_, _, items)| items.iter().find(|&&(iid, _, _)| iid == item_id))
        .map(|&(_, label, _)| label)
        .unwrap_or("指标")
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum CpuTempSource {
    #[default]
    Ec,
    Acpi,
    Off,
}

impl CpuTempSource {
    pub fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::Acpi,
            2 => Self::Off,
            _ => Self::Ec,
        }
    }

    pub fn to_index(self) -> usize {
        match self {
            Self::Ec => 0,
            Self::Acpi => 1,
            Self::Off => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum CpuPowerSource {
    #[default]
    Pkg,
    Pp0,
    Off,
}

impl CpuPowerSource {
    pub fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::Pp0,
            2 => Self::Off,
            _ => Self::Pkg,
        }
    }

    pub fn to_index(self) -> usize {
        match self {
            Self::Pkg => 0,
            Self::Pp0 => 1,
            Self::Off => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum FpsWarnPolicy {
    #[default]
    Off,
    FpsOnly,
    FpsAndLow1,
}

impl FpsWarnPolicy {
    pub fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::FpsOnly,
            2 => Self::FpsAndLow1,
            _ => Self::Off,
        }
    }

    pub fn to_index(self) -> usize {
        match self {
            Self::Off => 0,
            Self::FpsOnly => 1,
            Self::FpsAndLow1 => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum HudStyle {
    /// Full-width flush top bar modeled on GamePP (0 px top gap, colored section labels).
    #[default]
    TopStrip,
    /// Content-width flush top bar (flat top edge, smooth rounded bottom corners).
    TopNotch,
    /// Multi-row vertical compact card for screen corners and flush left/right edge docking.
    SideCard,
    /// Borderless text with crisp drop-shadow (horizontal at top/bottom, vertical on sides).
    MinimalText,
    /// Classic floating rounded capsule with thin border and vertical dividers.
    FloatingPill,
}

impl HudStyle {
    pub const ALL: &'static [Self] = &[
        Self::TopStrip,
        Self::TopNotch,
        Self::SideCard,
        Self::MinimalText,
        Self::FloatingPill,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::TopStrip => "顶部通栏（游戏加加风格）",
            Self::TopNotch => "顶部贴边条（上平下圆）",
            Self::SideCard => "角落竖排卡片（四角 / 侧边）",
            Self::MinimalText => "无框纯文字（极简阴影）",
            Self::FloatingPill => "经典悬浮胶囊",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::TopStrip => {
                "贴顶 0 px，监控栏背后带边缘模糊渐变阴影与分区彩色，还原游戏加加观感。"
            }
            Self::TopNotch => "贴顶 0 px 自适应宽度，顶边平贴屏幕、底角圆润，不遮挡屏幕两侧。",
            Self::SideCard => "多行竖排对齐卡片；放四角为圆角浮卡，放左右居中自动贴边吸附。",
            Self::MinimalText => "零背景框 + 暗色描边阴影，遮挡面积最小；支持横排、竖排与微调。",
            Self::FloatingPill => "独立圆角胶囊带细边框与分隔线，支持上下六方位与位置微调。",
        }
    }

    pub fn from_index(idx: usize) -> Self {
        Self::ALL.get(idx).copied().unwrap_or_default()
    }

    pub fn to_index(self) -> usize {
        Self::ALL.iter().position(|&s| s == self).unwrap_or(0)
    }

    pub fn supported_positions(self) -> &'static [HudPosition] {
        match self {
            Self::TopStrip => &[
                HudPosition::TopLeft,
                HudPosition::TopCenter,
                HudPosition::TopRight,
            ],
            Self::TopNotch => &[
                HudPosition::TopCenter,
                HudPosition::TopLeft,
                HudPosition::TopRight,
            ],
            Self::SideCard => &[
                HudPosition::TopLeft,
                HudPosition::TopRight,
                HudPosition::BottomLeft,
                HudPosition::BottomRight,
                HudPosition::MiddleLeft,
                HudPosition::MiddleRight,
            ],
            Self::MinimalText => &[
                HudPosition::TopLeft,
                HudPosition::TopCenter,
                HudPosition::TopRight,
                HudPosition::BottomLeft,
                HudPosition::BottomCenter,
                HudPosition::BottomRight,
                HudPosition::MiddleLeft,
                HudPosition::MiddleRight,
            ],
            Self::FloatingPill => &[
                HudPosition::TopCenter,
                HudPosition::TopLeft,
                HudPosition::TopRight,
                HudPosition::BottomCenter,
                HudPosition::BottomLeft,
                HudPosition::BottomRight,
            ],
        }
    }

    pub fn normalize_position(self, pos: HudPosition) -> HudPosition {
        let canonical = match pos {
            HudPosition::TopCenterSnapped => HudPosition::TopCenter,
            other => other,
        };
        let list = self.supported_positions();
        if list.contains(&canonical) {
            canonical
        } else {
            list[0]
        }
    }

    pub fn position_label(self, pos: HudPosition) -> &'static str {
        let p = self.normalize_position(pos);
        match self {
            Self::TopStrip => match p {
                HudPosition::TopLeft => "靠左对齐（游戏加加）",
                HudPosition::TopCenter => "居中对齐",
                HudPosition::TopRight => "靠右对齐",
                _ => "靠左对齐",
            },
            Self::TopNotch => match p {
                HudPosition::TopCenter => "顶部居中贴顶",
                HudPosition::TopLeft => "左上贴顶",
                HudPosition::TopRight => "右上贴顶",
                _ => "顶部居中贴顶",
            },
            Self::SideCard => match p {
                HudPosition::TopLeft => "左上角",
                HudPosition::TopRight => "右上角",
                HudPosition::BottomLeft => "左下角",
                HudPosition::BottomRight => "右下角",
                HudPosition::MiddleLeft => "左侧贴边",
                HudPosition::MiddleRight => "右侧贴边",
                _ => "左上角",
            },
            Self::MinimalText => match p {
                HudPosition::TopLeft => "左上角（横排）",
                HudPosition::TopCenter => "顶部居中（横排）",
                HudPosition::TopRight => "右上角（横排）",
                HudPosition::BottomLeft => "左下角（横排）",
                HudPosition::BottomCenter => "底部居中（横排）",
                HudPosition::BottomRight => "右下角（横排）",
                HudPosition::MiddleLeft => "左侧居中（竖排）",
                HudPosition::MiddleRight => "右侧居中（竖排）",
                _ => "左上角（横排）",
            },
            Self::FloatingPill => match p {
                HudPosition::TopCenter => "顶部居中",
                HudPosition::TopLeft => "左上角",
                HudPosition::TopRight => "右上角",
                HudPosition::BottomCenter => "底部居中",
                HudPosition::BottomLeft => "左下角",
                HudPosition::BottomRight => "右下角",
                _ => "顶部居中",
            },
        }
    }

    pub fn supports_offset_x(self, pos: HudPosition) -> bool {
        let p = self.normalize_position(pos);
        match self {
            Self::TopStrip => false,
            Self::TopNotch => true,
            Self::SideCard => !matches!(p, HudPosition::MiddleLeft | HudPosition::MiddleRight),
            Self::MinimalText | Self::FloatingPill => true,
        }
    }

    pub fn supports_offset_y(self, pos: HudPosition) -> bool {
        let _ = pos;
        matches!(
            self,
            Self::SideCard | Self::MinimalText | Self::FloatingPill
        )
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum HudPosition {
    TopCenterSnapped,
    #[default]
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
    MiddleLeft,
    MiddleRight,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OptimizationProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub builtin: bool,
    /// `Some("Hunter")` | `Some("Performance")` | `Some("Smart")` | `None` (no switch)
    #[serde(default)]
    pub perf_mode: Option<String>,
    /// `None` = follow system Hunter gear; `Some(1..=5)` = fixed gear when `perf_mode == Hunter`.
    #[serde(default)]
    pub hunter_gear: Option<u8>,
    /// Temporarily switch Windows AC power overlay to Best Performance and restore on exit.
    #[serde(default)]
    pub ac_perf_plan: bool,
    /// `None` = keep default, `Some("full")` | `Some("gaming")` | `Some("efficient")`.
    #[serde(default)]
    pub turbo_mode: Option<String>,
    /// Temporarily set NVIDIA PowerMizer to `max` (Prefer Maximum Performance) and restore on exit.
    #[serde(default)]
    pub nv_max_perf: bool,
    /// Temporarily switch monitor to highest refresh rate and restore on exit.
    #[serde(default = "default_true")]
    pub auto_high_hz: bool,
    /// Raise game process to `ABOVE_NORMAL_CLASS`, disable EcoQoS, and elevate I/O priority.
    #[serde(default = "default_true")]
    pub boost_priority: bool,
    /// Soft-pin game process to hybrid P-cores via `SetProcessDefaultCpuSets` (restored on exit).
    #[serde(default)]
    pub pin_game_p_cores: bool,
    /// Request 0.5 ms system timer resolution via `NtSetTimerResolution` while game runs.
    #[serde(default)]
    pub high_res_timer: bool,
    /// Legacy boolean kept for backward JSON compatibility; superseded by `memory_trim_tier`.
    #[serde(default)]
    pub memory_trim_on_launch: bool,
    /// Multi-level memory trim on game launch: `0` = Off, `1` = Light, `2` = Standard, `3` = Deep.
    #[serde(default)]
    pub memory_trim_tier: u8,
    /// ISLC-style low-overhead standby RAM guard while game runs (checks every 30 s).
    #[serde(default = "default_true")]
    pub auto_standby_guard: bool,
    /// Multi-level background/system process throttling:
    /// `0` = Off, `1` = Windows maintenance/indexing/telemetry (recommended), `2` = Deep (+ heavy user apps).
    #[serde(default = "default_bg_throttle_tier")]
    pub bg_throttle_tier: u8,
    /// Temporarily mute Windows desktop toast notifications during gameplay to prevent MPO dropouts.
    #[serde(default = "default_true")]
    pub suppress_notifications: bool,
    /// Prevent display dim/sleep during gameplay (`SetThreadExecutionState`).
    #[serde(default = "default_true")]
    pub keep_awake: bool,
    /// Automatically switch the active game window's IME to English / ASCII mode.
    #[serde(default = "default_true")]
    pub force_english_ime: bool,
    /// Block accidental Win-key presses while the active game is focused.
    #[serde(default)]
    pub lock_win_key: bool,
    /// On-demand Xbox Game Bar / quick screenshot lifecycle:
    /// `0` = Off (keep system default), `1` = Game Bar & quick screenshot on-demand (exit closes
    /// `BcastDVRUserService_*` + GameBar overlay), `2` = Mode 1 + exit idle Xbox tray helpers.
    /// Base Xbox login/auth/store/controller services are never stopped.
    #[serde(default)]
    pub xbox_on_demand_mode: u8,
}

fn default_bg_throttle_tier() -> u8 {
    1
}

impl OptimizationProfile {
    pub fn effective_memory_trim_tier(&self) -> u8 {
        if self.memory_trim_tier > 0 {
            self.memory_trim_tier.min(3)
        } else if self.memory_trim_on_launch {
            1
        } else {
            0
        }
    }

    pub fn enabled_tuning_count(&self) -> usize {
        let mut n = 0;
        if self.perf_mode.is_some() {
            n += 1;
        }
        if self.ac_perf_plan {
            n += 1;
        }
        if self.turbo_mode.is_some() {
            n += 1;
        }
        if self.nv_max_perf {
            n += 1;
        }
        if self.auto_high_hz {
            n += 1;
        }
        if self.boost_priority {
            n += 1;
        }
        if self.pin_game_p_cores {
            n += 1;
        }
        if self.high_res_timer {
            n += 1;
        }
        if self.effective_memory_trim_tier() > 0 {
            n += 1;
        }
        if self.auto_standby_guard {
            n += 1;
        }
        if self.bg_throttle_tier > 0 {
            n += 1;
        }
        if self.suppress_notifications {
            n += 1;
        }
        if self.keep_awake {
            n += 1;
        }
        if self.force_english_ime {
            n += 1;
        }
        if self.lock_win_key {
            n += 1;
        }
        if self.xbox_on_demand_mode > 0 {
            n += 1;
        }
        n
    }

    pub fn summary_line(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        match self.perf_mode.as_deref() {
            Some("Hunter") => match self.hunter_gear {
                Some(g) => parts.push(format!("狂战 {g} 档")),
                None => parts.push("狂战模式".into()),
            },
            Some("Performance") => parts.push("性能模式".into()),
            Some("Smart") => parts.push("智能模式".into()),
            _ => {}
        }
        if self.ac_perf_plan {
            parts.push("高性能电源".into());
        }
        match self.turbo_mode.as_deref() {
            Some("full") => parts.push("满血睿频".into()),
            Some("gaming") => parts.push("3.6G 游戏锁频".into()),
            Some("efficient") => parts.push("能效睿频".into()),
            _ => {}
        }
        if self.nv_max_perf {
            parts.push("独显最高性能".into());
        }
        if self.pin_game_p_cores {
            parts.push("P 核优先".into());
        }
        if self.high_res_timer {
            parts.push("0.5ms 计时器".into());
        }
        match self.effective_memory_trim_tier() {
            1 => parts.push("内存轻量清理".into()),
            2 => parts.push("内存标准清理".into()),
            3 => parts.push("内存深度清理".into()),
            _ => {}
        }
        if self.auto_standby_guard {
            parts.push("备用内存守护".into());
        }
        match self.bg_throttle_tier {
            1 => parts.push("系统进程限流".into()),
            2.. => parts.push("深度后台限流".into()),
            _ => {}
        }
        if self.suppress_notifications {
            parts.push("通知免打扰".into());
        }
        if self.force_english_ime {
            parts.push("英文输入法".into());
        }
        if self.lock_win_key {
            parts.push("锁 Win 键".into());
        }
        match self.xbox_on_demand_mode {
            1 => parts.push("Xbox 截屏按需".into()),
            2.. => parts.push("Xbox 截屏+托盘按需".into()),
            _ => {}
        }
        if parts.is_empty() {
            format!("已开启 {} 项基础调优", self.enabled_tuning_count())
        } else {
            parts.join(" · ")
        }
    }
}

pub fn builtin_optimization_profiles() -> Vec<OptimizationProfile> {
    let boost_mode = default_perf_mode();
    vec![
        OptimizationProfile {
            id: PRESET_PROFILE_3A.into(),
            name: "3A 显卡均衡（推荐）".into(),
            builtin: true,
            perf_mode: Some(boost_mode.clone()),
            hunter_gear: None,
            ac_perf_plan: true,
            turbo_mode: Some("gaming".into()),
            nv_max_perf: true,
            auto_high_hz: true,
            boost_priority: true,
            pin_game_p_cores: false,
            high_res_timer: true,
            memory_trim_on_launch: true,
            memory_trim_tier: 1,
            auto_standby_guard: true,
            bg_throttle_tier: 1,
            suppress_notifications: true,
            keep_awake: true,
            force_english_ime: true,
            lock_win_key: false,
            xbox_on_demand_mode: 0,
        },
        OptimizationProfile {
            id: PRESET_PROFILE_ESPORTS.into(),
            name: "竞技满血低延迟".into(),
            builtin: true,
            perf_mode: Some(boost_mode),
            hunter_gear: Some(5),
            ac_perf_plan: true,
            turbo_mode: Some("full".into()),
            nv_max_perf: true,
            auto_high_hz: true,
            boost_priority: true,
            pin_game_p_cores: true,
            high_res_timer: true,
            memory_trim_on_launch: true,
            memory_trim_tier: 2,
            auto_standby_guard: true,
            bg_throttle_tier: 2,
            suppress_notifications: true,
            keep_awake: true,
            force_english_ime: true,
            lock_win_key: true,
            xbox_on_demand_mode: 0,
        },
        OptimizationProfile {
            id: PRESET_PROFILE_QUIET.into(),
            name: "轻量温控".into(),
            builtin: true,
            perf_mode: Some("Performance".into()),
            hunter_gear: None,
            ac_perf_plan: false,
            turbo_mode: None,
            nv_max_perf: false,
            auto_high_hz: true,
            boost_priority: true,
            pin_game_p_cores: false,
            high_res_timer: false,
            memory_trim_on_launch: false,
            memory_trim_tier: 0,
            auto_standby_guard: false,
            bg_throttle_tier: 1,
            suppress_notifications: false,
            keep_awake: true,
            force_english_ime: false,
            lock_win_key: false,
            xbox_on_demand_mode: 0,
        },
    ]
}

fn profiles_cache() -> &'static Mutex<Option<(String, Vec<OptimizationProfile>)>> {
    static CACHE: OnceLock<Mutex<Option<(String, Vec<OptimizationProfile>)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn read_profiles_from_raw(raw: Option<String>) -> Vec<OptimizationProfile> {
    let builtins = builtin_optimization_profiles();
    let Some(json) = raw else {
        if let Ok(mut guard) = profiles_cache().lock() {
            *guard = None;
        }
        return builtins;
    };
    if let Ok(guard) = profiles_cache().lock() {
        if let Some((cached_raw, cached_profiles)) = guard.as_ref() {
            if cached_raw == &json {
                return cached_profiles.clone();
            }
        }
    }
    let saved: Vec<OptimizationProfile> = serde_json::from_str(&json).unwrap_or_default();
    let out = if saved.is_empty() {
        builtins
    } else {
        let mut out = Vec::with_capacity(saved.len().max(builtins.len()));
        let mut seen = Vec::new();
        for mut p in saved {
            if p.id.trim().is_empty() || seen.iter().any(|x: &String| x == &p.id) {
                continue;
            }
            p.builtin = builtins.iter().any(|b| b.id == p.id);
            if p.name.trim().is_empty() {
                p.name = builtins
                    .iter()
                    .find(|b| b.id == p.id)
                    .map(|b| b.name.clone())
                    .unwrap_or_else(|| "自定义方案".into());
            }
            seen.push(p.id.clone());
            out.push(p);
        }
        for b in builtins {
            if !seen.iter().any(|x| x == &b.id) {
                out.push(b);
            }
        }
        out
    };
    if let Ok(mut guard) = profiles_cache().lock() {
        *guard = Some((json, out.clone()));
    }
    out
}

pub fn list_profiles() -> Vec<OptimizationProfile> {
    read_profiles_from_raw(registry::read_hkcu_string(
        H_SUPER_KEY,
        GAME_MODE_PROFILES_KEY,
    ))
}

pub fn save_profiles(profiles: &[OptimizationProfile]) -> Result<(), String> {
    let json = serde_json::to_string(profiles).map_err(|e| e.to_string())?;
    registry::write_hkcu_string(H_SUPER_KEY, GAME_MODE_PROFILES_KEY, Some(&json))?;
    if let Ok(mut guard) = profiles_cache().lock() {
        *guard = None;
    }
    Ok(())
}

pub fn upsert_profile(
    mut profile: OptimizationProfile,
) -> Result<Vec<OptimizationProfile>, String> {
    if profile.name.trim().is_empty() {
        profile.name = "自定义方案".into();
    } else {
        profile.name = profile.name.trim().chars().take(28).collect();
    }
    let mut profiles = list_profiles();
    if let Some(existing) = profiles.iter_mut().find(|p| p.id == profile.id) {
        profile.builtin = existing.builtin;
        *existing = profile;
    } else {
        profile.builtin = false;
        profiles.push(profile);
    }
    save_profiles(&profiles)?;
    Ok(profiles)
}

pub fn create_custom_profile(
    base: Option<&OptimizationProfile>,
    name: String,
) -> Result<(OptimizationProfile, Vec<OptimizationProfile>), String> {
    let mut prof = base
        .cloned()
        .unwrap_or_else(|| builtin_optimization_profiles().remove(0));
    let id = format!("custom_{}", now_ms());
    prof.id = id;
    prof.builtin = false;
    prof.name = if name.trim().is_empty() {
        "自定义方案".into()
    } else {
        name.trim().chars().take(28).collect()
    };
    let profiles = upsert_profile(prof.clone())?;
    Ok((prof, profiles))
}

pub fn delete_profile(id: &str) -> Result<Vec<OptimizationProfile>, String> {
    let mut profiles = list_profiles();
    if profiles.iter().any(|p| p.id == id && p.builtin) {
        return Err("内置方案不可删除，可恢复默认或直接修改参数".into());
    }
    profiles.retain(|p| p.id != id);
    save_profiles(&profiles)?;

    let mut cfg = read_config();
    if cfg.default_profile_id == id {
        cfg.default_profile_id = PRESET_PROFILE_3A.into();
        let _ = save_config(&cfg);
    }
    let mut rules = list_rules();
    let mut rules_changed = false;
    for r in &mut rules {
        if r.profile_id.as_deref() == Some(id) {
            r.profile_id = None;
            rules_changed = true;
        }
    }
    if rules_changed {
        let _ = save_rules(&rules);
    }
    Ok(profiles)
}

pub fn reset_builtin_profile(id: &str) -> Result<Vec<OptimizationProfile>, String> {
    let def = builtin_optimization_profiles()
        .into_iter()
        .find(|b| b.id == id)
        .ok_or_else(|| "仅内置方案支持恢复默认".to_string())?;
    upsert_profile(def)
}

pub fn find_profile<'a>(
    profiles: &'a [OptimizationProfile],
    id: &str,
) -> Option<&'a OptimizationProfile> {
    profiles.iter().find(|p| p.id == id)
}

pub fn resolve_rule_profile(
    rule: &AppProfileRule,
    cfg: &GameModeConfig,
    profiles: &[OptimizationProfile],
) -> OptimizationProfile {
    let mut chosen = rule
        .profile_id
        .as_deref()
        .and_then(|id| find_profile(profiles, id))
        .or_else(|| find_profile(profiles, &cfg.default_profile_id))
        .or_else(|| profiles.first())
        .cloned()
        .unwrap_or_else(|| builtin_optimization_profiles().remove(0));

    // Preserve explicit legacy per-rule Hunter gear override if set.
    if rule.profile_id.is_none() && rule.hunter_gear.is_some() {
        chosen.hunter_gear = rule.hunter_gear;
    }
    if chosen.perf_mode.as_deref() == Some("Hunter") && !performance_mode::is_hunter_supported() {
        chosen.perf_mode = Some("Performance".into());
        chosen.hunter_gear = None;
    }
    chosen
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GameModeConfig {
    #[serde(default = "default_profile_id")]
    pub default_profile_id: String,
    #[serde(default = "default_perf_mode")]
    pub default_perf_mode: String,
    /// `None` = follow saved system Hunter gear; `Some(1..=5)` = fixed gear for Game Mode.
    #[serde(default)]
    pub default_hunter_gear: Option<u8>,
    #[serde(default = "default_grace_secs")]
    pub exit_grace_secs: u32,
    #[serde(default = "default_true")]
    pub etw_enabled: bool,
    #[serde(default = "default_true")]
    pub hud_enabled: bool,
    /// Anchor HUD inside the game window's client rect & follow its Z-order (works in windowed mode too).
    #[serde(default = "default_true")]
    pub hud_anchor_game_window: bool,
    /// Wait until a game window actually becomes fullscreen/borderless before pulling up HUD.
    #[serde(default = "default_true")]
    pub wait_fullscreen_for_hud: bool,
    #[serde(default = "default_true")]
    pub keep_hud_while_running: bool,
    #[serde(default = "default_true")]
    pub launch_osd_enabled: bool,
    #[serde(default = "default_true")]
    pub hud_hotkey_enabled: bool,
    #[serde(default = "default_true")]
    pub auto_fullscreen_detect: bool,
    #[serde(default = "default_true")]
    pub record_history: bool,
    #[serde(default)]
    pub hud_style: HudStyle,
    #[serde(default)]
    pub hud_position: HudPosition,
    #[serde(default)]
    pub hud_offset_x: i16,
    #[serde(default)]
    pub hud_offset_y: i16,
    #[serde(default = "default_true")]
    pub hud_colored_labels: bool,
    #[serde(default = "default_hud_refresh_ms")]
    pub hud_refresh_ms: u32,
    #[serde(default)]
    pub hud_reduce_motion: bool,
    #[serde(default = "default_hud_opacity")]
    pub hud_opacity_pct: u8,
    #[serde(default = "default_hud_font_family")]
    pub hud_font_family: String,
    #[serde(default = "default_hud_font_size")]
    pub hud_font_size: u8,
    #[serde(default)]
    pub temp_warn_enabled: bool,
    #[serde(default = "default_temp_warn_c")]
    pub temp_warn_c: u32,
    #[serde(default = "default_temp_hot_c")]
    pub temp_hot_c: u32,
    #[serde(default)]
    pub fps_warn_policy: FpsWarnPolicy,
    #[serde(default = "default_fps_warn_fps")]
    pub fps_warn_fps: u32,
    #[serde(default = "default_fps_crit_fps")]
    pub fps_crit_fps: u32,
    #[serde(default)]
    pub cpu_temp_source: CpuTempSource,
    #[serde(default)]
    pub cpu_power_source: CpuPowerSource,
    #[serde(default = "default_true")]
    pub show_fps: bool,
    #[serde(default = "default_true")]
    pub show_low1: bool,
    #[serde(default)]
    pub show_frametime: bool,
    #[serde(default = "default_true")]
    pub show_cpu: bool,
    #[serde(default = "default_true")]
    pub show_gpu: bool,
    #[serde(default = "default_true")]
    pub show_vram: bool,
    #[serde(default = "default_true")]
    pub show_ram: bool,
    #[serde(default = "default_true")]
    pub show_clock: bool,
    #[serde(default)]
    pub hud_layout: Vec<HudSectionConfig>,
}

// Only HUD metric booleans are needed to construct/reset a layout. Keep
// these shared defaults separate from the device-dependent performance default.
#[derive(Clone, Copy)]
struct HudMetricFlags {
    show_fps: bool,
    show_low1: bool,
    show_frametime: bool,
    show_cpu: bool,
    show_gpu: bool,
    show_vram: bool,
    show_ram: bool,
    show_clock: bool,
}
const DEFAULT_HUD_METRIC_FLAGS: HudMetricFlags = HudMetricFlags {
    show_fps: true,
    show_low1: true,
    show_frametime: false,
    show_cpu: true,
    show_gpu: true,
    show_vram: true,
    show_ram: true,
    show_clock: true,
};
impl HudMetricFlags {
    fn layout(self) -> Vec<HudSectionConfig> {
        HUD_LAYOUT_SPEC
            .iter()
            .map(|&(sec_id, _, items)| {
                let sec_enabled = match sec_id {
                    "fps" => self.show_fps || self.show_low1 || self.show_frametime,
                    "cpu" => self.show_cpu,
                    "gpu" => self.show_gpu,
                    "vram" => self.show_vram,
                    "sys" => self.show_ram || self.show_clock,
                    _ => true,
                };
                let items = items
                    .iter()
                    .map(|&(item_id, _, def_on)| {
                        let enabled = match (sec_id, item_id) {
                            ("fps", "fps") => self.show_fps,
                            ("fps", "low1") => self.show_low1,
                            ("fps", "ft") => self.show_frametime,
                            ("cpu", "temp") | ("cpu", "power") => def_on,
                            ("gpu", _) => self.show_gpu,
                            ("vram", "used") => self.show_vram,
                            ("vram", "temp") => false,
                            ("vram", "freq") => self.show_vram,
                            ("sys", "ram_pct") => self.show_ram,
                            ("sys", "ram_used") => def_on && self.show_ram,
                            ("sys", "clock") => self.show_clock,
                            _ => def_on,
                        };
                        HudItemConfig {
                            id: item_id.to_string(),
                            enabled,
                        }
                    })
                    .collect();
                HudSectionConfig {
                    id: sec_id.to_string(),
                    enabled: sec_enabled,
                    items,
                }
            })
            .collect()
    }
}

impl GameModeConfig {
    pub fn default_layout_from_flags(&self) -> Vec<HudSectionConfig> {
        HudMetricFlags {
            show_fps: self.show_fps,
            show_low1: self.show_low1,
            show_frametime: self.show_frametime,
            show_cpu: self.show_cpu,
            show_gpu: self.show_gpu,
            show_vram: self.show_vram,
            show_ram: self.show_ram,
            show_clock: self.show_clock,
        }
        .layout()
    }

    pub fn normalized_hud_layout(&self) -> Vec<HudSectionConfig> {
        if self.hud_layout.is_empty() {
            return self.default_layout_from_flags();
        }
        let has_explicit_vram = self.hud_layout.iter().any(|s| s.id == "vram");
        let mut out: Vec<HudSectionConfig> = Vec::with_capacity(HUD_LAYOUT_SPEC.len());
        let mut seen_secs = Vec::new();
        for sec in &self.hud_layout {
            let Some(&(_, _, spec_items)) =
                HUD_LAYOUT_SPEC.iter().find(|&&(id, _, _)| id == sec.id)
            else {
                continue;
            };
            if seen_secs.iter().any(|s| s == &sec.id) {
                continue;
            }
            seen_secs.push(sec.id.clone());
            let mut items: Vec<HudItemConfig> = Vec::with_capacity(spec_items.len());
            let mut seen_items = Vec::new();
            let mut migrated_vram_items: Vec<HudItemConfig> = Vec::new();
            let mut seen_migrated_vram = Vec::new();

            for it in &sec.items {
                if sec.id == "sys" && it.id == "ram" {
                    // Migrate legacy single `ram` toggle into split `ram_pct` + `ram_used`.
                    for migrated in ["ram_pct", "ram_used"] {
                        if !seen_items.iter().any(|x| x == migrated) {
                            seen_items.push(migrated.to_string());
                            items.push(HudItemConfig {
                                id: migrated.to_string(),
                                enabled: it.enabled,
                            });
                        }
                    }
                    continue;
                }
                if sec.id == "gpu" && !has_explicit_vram {
                    let mapped_vram = match it.id.as_str() {
                        "vram" => Some("used"),
                        "vram_temp" => Some("temp"),
                        "vram_freq" => Some("freq"),
                        _ => None,
                    };
                    if let Some(new_id) = mapped_vram {
                        if !seen_migrated_vram.iter().any(|x| x == new_id) {
                            seen_migrated_vram.push(new_id.to_string());
                            migrated_vram_items.push(HudItemConfig {
                                id: new_id.to_string(),
                                enabled: it.enabled,
                            });
                        }
                        continue;
                    }
                }
                if spec_items.iter().any(|&(sid, _, _)| sid == it.id)
                    && !seen_items.iter().any(|x| x == &it.id)
                {
                    seen_items.push(it.id.clone());
                    items.push(it.clone());
                }
            }
            for &(sid, _, def_on) in spec_items {
                if !seen_items.iter().any(|x| x == sid) {
                    items.push(HudItemConfig {
                        id: sid.to_string(),
                        enabled: def_on,
                    });
                }
            }
            out.push(HudSectionConfig {
                id: sec.id.clone(),
                enabled: sec.enabled,
                items,
            });

            // Migrate legacy VRAM sub-items out of `gpu` into a dedicated `vram` section right after `gpu`.
            if sec.id == "gpu" && !has_explicit_vram && !seen_secs.iter().any(|s| s == "vram") {
                if let Some(&(_, _, vram_spec)) =
                    HUD_LAYOUT_SPEC.iter().find(|&&(id, _, _)| id == "vram")
                {
                    for &(sid, _, def_on) in vram_spec {
                        if !seen_migrated_vram.iter().any(|x| x == sid) {
                            migrated_vram_items.push(HudItemConfig {
                                id: sid.to_string(),
                                enabled: def_on,
                            });
                        }
                    }
                    seen_secs.push("vram".to_string());
                    out.push(HudSectionConfig {
                        id: "vram".to_string(),
                        enabled: sec.enabled,
                        items: migrated_vram_items,
                    });
                }
            }
        }
        let defaults = self.default_layout_from_flags();
        for def_sec in defaults {
            if !seen_secs.iter().any(|s| s == &def_sec.id) {
                out.push(def_sec);
            }
        }
        out
    }

    fn sync_legacy_flags_from_layout(&mut self) {
        let layout = self.normalized_hud_layout();
        let has_item = |sec: &str, item: &str| {
            layout
                .iter()
                .find(|s| s.id == sec)
                .is_some_and(|s| s.items.iter().any(|i| i.id == item && i.enabled))
        };
        let sec_on = |sec: &str| {
            layout
                .iter()
                .find(|s| s.id == sec)
                .is_some_and(|s| s.enabled)
        };

        self.show_fps = sec_on("fps") && has_item("fps", "fps");
        self.show_low1 = sec_on("fps") && has_item("fps", "low1");
        self.show_frametime = sec_on("fps") && has_item("fps", "ft");
        self.show_cpu = sec_on("cpu")
            && layout
                .iter()
                .find(|s| s.id == "cpu")
                .is_some_and(|s| s.items.iter().any(|i| i.enabled));
        self.show_gpu = sec_on("gpu")
            && ["temp", "load", "power", "freq"]
                .iter()
                .any(|&it| has_item("gpu", it));
        self.show_vram = sec_on("vram")
            && ["used", "temp", "freq"]
                .iter()
                .any(|&it| has_item("vram", it));
        self.show_ram =
            sec_on("sys") && (has_item("sys", "ram_pct") || has_item("sys", "ram_used"));
        self.show_clock = sec_on("sys") && has_item("sys", "clock");
        self.hud_layout = layout;
    }

    pub fn has_enabled_item(&self, section_id: &str, item_id: &str) -> bool {
        self.normalized_hud_layout()
            .iter()
            .find(|s| s.id == section_id && s.enabled)
            .is_some_and(|s| s.items.iter().any(|i| i.id == item_id && i.enabled))
    }

    pub fn has_any_fps_item(&self) -> bool {
        self.normalized_hud_layout()
            .iter()
            .find(|s| s.id == "fps" && s.enabled)
            .is_some_and(|s| s.items.iter().any(|i| i.enabled))
    }

    pub fn set_hud_section_enabled(&mut self, section_id: &str, on: bool) {
        let mut layout = self.normalized_hud_layout();
        if let Some(sec) = layout.iter_mut().find(|s| s.id == section_id) {
            sec.enabled = on;
        }
        self.hud_layout = layout;
        self.sync_legacy_flags_from_layout();
    }

    pub fn set_hud_item_enabled(&mut self, section_id: &str, item_id: &str, on: bool) {
        let mut layout = self.normalized_hud_layout();
        if let Some(sec) = layout.iter_mut().find(|s| s.id == section_id) {
            if let Some(it) = sec.items.iter_mut().find(|i| i.id == item_id) {
                it.enabled = on;
            }
        }
        self.hud_layout = layout;
        self.sync_legacy_flags_from_layout();
    }

    pub fn move_hud_section(&mut self, section_id: &str, delta: isize) {
        let mut layout = self.normalized_hud_layout();
        if let Some(idx) = layout.iter().position(|s| s.id == section_id) {
            let target = idx as isize + delta;
            if target >= 0 && (target as usize) < layout.len() {
                layout.swap(idx, target as usize);
            }
        }
        self.hud_layout = layout;
        self.sync_legacy_flags_from_layout();
    }

    pub fn move_hud_item(&mut self, section_id: &str, item_id: &str, delta: isize) {
        let mut layout = self.normalized_hud_layout();
        if let Some(sec) = layout.iter_mut().find(|s| s.id == section_id) {
            if let Some(idx) = sec.items.iter().position(|i| i.id == item_id) {
                let target = idx as isize + delta;
                if target >= 0 && (target as usize) < sec.items.len() {
                    sec.items.swap(idx, target as usize);
                }
            }
        }
        self.hud_layout = layout;
        self.sync_legacy_flags_from_layout();
    }

    pub fn reset_hud_layout(&mut self) {
        // Layout reset must not query Hunter support via Self::default().
        // Build exactly the former fresh layout and keep every non-layout
        // preference, including the actual selected performance mode.
        self.hud_layout = DEFAULT_HUD_METRIC_FLAGS.layout();
        self.sync_legacy_flags_from_layout();
    }
}

impl Default for GameModeConfig {
    fn default() -> Self {
        Self {
            default_profile_id: default_profile_id(),
            default_perf_mode: default_perf_mode(),
            default_hunter_gear: None,
            exit_grace_secs: default_grace_secs(),
            etw_enabled: true,
            hud_enabled: true,
            hud_anchor_game_window: true,
            wait_fullscreen_for_hud: true,
            keep_hud_while_running: true,
            launch_osd_enabled: true,
            hud_hotkey_enabled: true,
            auto_fullscreen_detect: true,
            record_history: true,
            hud_style: HudStyle::TopStrip,
            hud_position: HudPosition::TopLeft,
            hud_offset_x: 0,
            hud_offset_y: 0,
            hud_colored_labels: true,
            hud_refresh_ms: default_hud_refresh_ms(),
            hud_reduce_motion: false,
            hud_opacity_pct: default_hud_opacity(),
            hud_font_family: default_hud_font_family(),
            hud_font_size: default_hud_font_size(),
            temp_warn_enabled: false,
            temp_warn_c: default_temp_warn_c(),
            temp_hot_c: default_temp_hot_c(),
            fps_warn_policy: FpsWarnPolicy::Off,
            fps_warn_fps: default_fps_warn_fps(),
            fps_crit_fps: default_fps_crit_fps(),
            cpu_temp_source: CpuTempSource::Ec,
            cpu_power_source: CpuPowerSource::Pkg,
            show_fps: DEFAULT_HUD_METRIC_FLAGS.show_fps,
            show_low1: DEFAULT_HUD_METRIC_FLAGS.show_low1,
            show_frametime: DEFAULT_HUD_METRIC_FLAGS.show_frametime,
            show_cpu: DEFAULT_HUD_METRIC_FLAGS.show_cpu,
            show_gpu: DEFAULT_HUD_METRIC_FLAGS.show_gpu,
            show_vram: DEFAULT_HUD_METRIC_FLAGS.show_vram,
            show_ram: DEFAULT_HUD_METRIC_FLAGS.show_ram,
            show_clock: DEFAULT_HUD_METRIC_FLAGS.show_clock,
            hud_layout: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppProfileRule {
    pub exe_name: String,
    #[serde(default)]
    pub policy: ProcessPolicy,
    /// `None` = follow `GameModeConfig.default_profile_id`; `Some(id)` = per-process scheme override.
    #[serde(default)]
    pub profile_id: Option<String>,
    pub performance_mode: Option<String>,
    /// `None` = follow global Game Mode default gear (which may follow system default).
    #[serde(default)]
    pub hunter_gear: Option<u8>,
    pub turbo_mode: Option<String>,
    pub refresh_hz: Option<u32>,
    pub color_mode: Option<String>,
    #[serde(default = "default_true")]
    pub etw_enabled: bool,
    #[serde(default)]
    pub display_name: Option<String>,
    /// True when automatically added by borderless/fullscreen detection.
    #[serde(default)]
    pub auto_added: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProcessHistoryEntry {
    pub exe_name: String,
    #[serde(default)]
    pub exe_path: String,
    #[serde(default)]
    pub last_title: String,
    #[serde(default)]
    pub enter_count: u32,
    #[serde(default)]
    pub total_secs: u64,
    #[serde(default)]
    pub last_seen_ms: u64,
    #[serde(default)]
    pub last_pid: u32,
    #[serde(default)]
    pub auto_added: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GameSessionRecord {
    pub exe_name: String,
    pub policy: ProcessPolicy,
    #[serde(default)]
    pub applied_mode: Option<String>,
    #[serde(default)]
    pub applied_gear: Option<u8>,
    #[serde(default)]
    pub etw_active: bool,
    pub started_ms: u64,
    #[serde(default)]
    pub duration_secs: u64,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ActiveGameStatus {
    #[serde(default)]
    pub generation: u64,
    pub active_exe: Option<String>,
    pub active_pid: Option<u32>,
    pub active_hwnd: Option<isize>,
    pub policy: Option<ProcessPolicy>,
    #[serde(default)]
    pub applied_profile_name: Option<String>,
    pub applied_mode: Option<String>,
    pub applied_gear: Option<u8>,
    pub hud_wanted: bool,
    pub etw_wanted: bool,
    pub etw_status: String,
    pub in_grace_period: bool,
    #[serde(default)]
    pub waiting_for_fullscreen: bool,
    #[serde(default)]
    pub last_trimmed_mib: Option<f64>,
    #[serde(default)]
    pub throttled_proc_count: usize,
    pub status_note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningProcessInfo {
    pub exe_name: String,
    pub exe_path: String,
    pub title: String,
    pub pid: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppProfilesState {
    pub enabled: bool,
    pub active_exe: Option<String>,
    pub rules: Vec<AppProfileRule>,
    pub profiles: Vec<OptimizationProfile>,
    pub config: GameModeConfig,
    pub live: ActiveGameStatus,
}

#[derive(Debug, Clone, Default)]
struct SavedBaseline {
    journal: RecoveryJournal,
    runtime: game_tuning::RuntimeTuningBaseline,
}

impl SavedBaseline {
    fn has_any_runtime_applied(&self) -> bool {
        self.journal.has_runtime()
            || self.runtime.proc_boost.is_some()
            || self.runtime.bg_throttled_count > 0
            || self.runtime.timer_raised
            || self.runtime.standby_guard_active
            || self.runtime.notifications_suppressed
            || self.runtime.keep_awake_applied
            || self.runtime.win_key_locked
            || self.runtime.xbox_on_demand_mode > 0
    }
}

#[derive(Debug, Clone, Default)]
struct ActiveSession {
    generation: u64,
    grace_gen: u64,
    exe: Option<String>,
    pid: u32,
    hwnd: isize,
    policy: Option<ProcessPolicy>,
    applied_profile_id: Option<String>,
    applied_profile_name: Option<String>,
    applied_mode: Option<String>,
    applied_gear: Option<u8>,
    started_ms: u64,
    hud_unlocked: bool,
    hud_wanted: bool,
    etw_wanted: bool,
    last_trimmed_mib: Option<f64>,
    throttled_proc_count: usize,
    note: Option<String>,
    baseline: Option<SavedBaseline>,
    in_grace: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualOverrideField {
    PerformanceMode,
    RefreshRate,
}

#[derive(Debug, Clone, Copy)]
enum CoordEvent {
    Foreground { hwnd_raw: isize, allow_arm: bool },
    GraceExpired(u64),
    FsRecheckTick,
    ThrottleMaintenanceTick,
    ProcessExited(u32, u64),
    PowerChanged,
    ManualOverride(ManualOverrideField),
    SyncConfig,
    ReconcileGpuOc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfigDigest {
    enabled: bool,
    cfg_raw: Option<String>,
    rules_raw: Option<String>,
    profiles_raw: Option<String>,
}

type GpuOcDigest = (Option<u32>, Option<u32>, Option<u32>, Option<u32>);

#[derive(Debug, Clone, Default)]
struct WatcherDigests {
    config: Option<ConfigDigest>,
    gpu_oc: Option<GpuOcDigest>,
}

fn watcher_digests() -> &'static Mutex<WatcherDigests> {
    static DIGESTS: OnceLock<Mutex<WatcherDigests>> = OnceLock::new();
    DIGESTS.get_or_init(|| Mutex::new(WatcherDigests::default()))
}

fn read_config_digest() -> ConfigDigest {
    ConfigDigest {
        enabled: is_enabled(),
        cfg_raw: registry::read_hkcu_string(H_SUPER_KEY, GAME_MODE_CFG_KEY),
        rules_raw: registry::read_hkcu_string(H_SUPER_KEY, "AppProfiles.Rules"),
        profiles_raw: registry::read_hkcu_string(H_SUPER_KEY, GAME_MODE_PROFILES_KEY),
    }
}

fn read_gpu_oc_digest() -> GpuOcDigest {
    (
        registry::read_hkcu_dword(H_SUPER_KEY, "GpuOc.ApplyOnGameMode"),
        registry::read_hkcu_dword(H_SUPER_KEY, "GpuOc.ApplyOnBoot"),
        registry::read_hkcu_dword(H_SUPER_KEY, "GpuOc.CoreMhz"),
        registry::read_hkcu_dword(H_SUPER_KEY, "GpuOc.MemMhz"),
    )
}

fn update_watcher_digests(
    cache: &mut WatcherDigests,
    cfg: ConfigDigest,
    gpu: GpuOcDigest,
) -> (bool, bool) {
    let cfg_changed = cache.config.as_ref() != Some(&cfg);
    let gpu_changed = cache.gpu_oc.as_ref() != Some(&gpu);
    cache.config = Some(cfg);
    cache.gpu_oc = Some(gpu);
    (cfg_changed, gpu_changed)
}

static WATCHER_STARTED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "auto-theme-p5")]
static THEME_WATCHER_READY: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "auto-theme-p5")]
pub fn auto_theme_game_active() -> Option<bool> {
    if !is_enabled() {
        return Some(false);
    }
    if !THEME_WATCHER_READY.load(Ordering::SeqCst) {
        return None;
    }
    session_lock()
        .try_lock()
        .ok()
        .map(|s| s.exe.is_some() || s.in_grace)
}
static WATCHER_STOP: AtomicBool = AtomicBool::new(false);
static WATCHER_TID: AtomicU32 = AtomicU32::new(0);
static WATCHER_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static COORD_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static WATCHER_LIFECYCLE: Mutex<()> = Mutex::new(());
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static GENERATION: AtomicU64 = AtomicU64::new(0);

fn next_generation() -> u64 {
    GENERATION.fetch_max(now_ms(), Ordering::SeqCst);
    GENERATION.fetch_add(1, Ordering::SeqCst) + 1
}

static ACTIVE_SESSION: OnceLock<Mutex<ActiveSession>> = OnceLock::new();
static HISTORY_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn session_lock() -> &'static Mutex<ActiveSession> {
    ACTIVE_SESSION.get_or_init(|| Mutex::new(ActiveSession::default()))
}

fn history_guard() -> &'static Mutex<()> {
    HISTORY_LOCK.get_or_init(|| Mutex::new(()))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn normalize_exe_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"');
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
    if base.is_empty() {
        return None;
    }
    let lower = base.to_ascii_lowercase();
    if lower.ends_with(".exe") {
        Some(lower)
    } else {
        Some(format!("{lower}.exe"))
    }
}

/// Shell/system popup executables ignored by grace exit and auto-detection.
pub fn is_ignored_shell_exe(exe: &str) -> bool {
    matches!(
        exe.to_ascii_lowercase().as_str(),
        "magicdeck.exe"
            | "explorer.exe"
            | "searchhost.exe"
            | "startmenuexperiencehost.exe"
            | "shellexperiencehost.exe"
            | "shellhost.exe"
            | "textinputhost.exe"
            | "applicationframehost.exe"
            | "lockapp.exe"
            | "logonui.exe"
            | "dwm.exe"
            | "csrss.exe"
            | "sihost.exe"
            | "ctfmon.exe"
            | "taskmgr.exe"
            | "rundll32.exe"
            | "consent.exe"
    )
}

/// Common non-game apps (browsers, media players, editors, Office) excluded from automatic
/// borderless/fullscreen whitelisting. Users can still whitelist them explicitly by hand.
pub fn is_non_game_fullscreen_exe(exe: &str) -> bool {
    matches!(
        exe.to_ascii_lowercase().as_str(),
        "msedge.exe"
            | "chrome.exe"
            | "firefox.exe"
            | "brave.exe"
            | "opera.exe"
            | "vivaldi.exe"
            | "360chrome.exe"
            | "360se.exe"
            | "qqbrowser.exe"
            | "quark.exe"
            | "code.exe"
            | "cursor.exe"
            | "windsurf.exe"
            | "devenv.exe"
            | "idea64.exe"
            | "pycharm64.exe"
            | "clion64.exe"
            | "windowsterminal.exe"
            | "powerpnt.exe"
            | "winword.exe"
            | "excel.exe"
            | "wps.exe"
            | "wpp.exe"
            | "et.exe"
            | "vlc.exe"
            | "mpv.exe"
            | "potplayermini64.exe"
            | "potplayermini.exe"
            | "bilibili.exe"
            | "qqmusic.exe"
            | "cloudmusic.exe"
            | "photos.exe"
            | "microsoft.photos.exe"
            | "snippingtool.exe"
            | "screenclippinghost.exe"
            | "mstsc.exe"
            | "obs64.exe"
            | "wechat.exe"
            | "weixin.exe"
            | "qq.exe"
            | "feishu.exe"
            | "dingtalk.exe"
    )
}

/// Returns `true` when `hwnd` is a visible, uncloaked borderless-fullscreen or exclusive-fullscreen window.
fn is_borderless_or_fullscreen(hwnd: windows::Win32::Foundation::HWND) -> bool {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Dwm::{
        DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
    };
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetWindowLongW, GetWindowRect, IsIconic, IsWindowVisible, GWL_STYLE,
        WS_CAPTION,
    };

    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        let mut cls_buf = [0u16; 64];
        let cls_len = GetClassNameW(hwnd, &mut cls_buf);
        if cls_len > 0 {
            let cls = String::from_utf16_lossy(&cls_buf[..cls_len as usize]);
            if matches!(
                cls.as_str(),
                "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
            ) {
                return false;
            }
        }
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return false;
        }

        let mut wr = RECT::default();
        let got_rect = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut wr as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
            || GetWindowRect(hwnd, &mut wr).is_ok();
        if !got_rect {
            return false;
        }

        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return false;
        }
        let mon = mi.rcMonitor;
        let work = mi.rcWork;
        let mon_w = mon.right - mon.left;
        let mon_h = mon.bottom - mon.top;
        if mon_w < 640 || mon_h < 480 {
            return false;
        }

        let tol = 4;
        let covers_monitor = wr.left <= mon.left + tol
            && wr.top <= mon.top + tol
            && wr.right >= mon.right - tol
            && wr.bottom >= mon.bottom - tol;
        if !covers_monitor {
            return false;
        }

        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let has_caption = (style & WS_CAPTION.0) == WS_CAPTION.0;
        let taskbar_present = work.left != mon.left
            || work.top != mon.top
            || work.right != mon.right
            || work.bottom != mon.bottom;
        let covers_taskbar = taskbar_present
            && (wr.bottom > work.bottom + 2
                || wr.top < work.top - 2
                || wr.left < work.left - 2
                || wr.right > work.right + 2);

        !has_caption || covers_taskbar
    }
}

pub fn is_enabled() -> bool {
    registry::read_hkcu_flag(H_SUPER_KEY, "AppProfiles.Enabled").unwrap_or(false)
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    registry::write_hkcu_flag(H_SUPER_KEY, "AppProfiles.Enabled", Some(enabled))?;
    if enabled {
        if !crate::reactor::is_window_only_mode() {
            start_watcher();
        }
    } else if !crate::reactor::is_window_only_mode() {
        stop_watcher();
    }
    Ok(())
}

fn parse_and_normalize_config(json: &str) -> Option<GameModeConfig> {
    serde_json::from_str::<GameModeConfig>(json)
        .ok()
        .map(|mut cfg| {
            cfg.exit_grace_secs = cfg.exit_grace_secs.min(60);
            cfg.hud_refresh_ms = normalize_hud_refresh_ms(cfg.hud_refresh_ms);
            let min_opacity = if cfg.hud_style == HudStyle::TopStrip {
                0
            } else {
                15
            };
            cfg.hud_opacity_pct = cfg.hud_opacity_pct.clamp(min_opacity, 100);
            cfg.hud_font_size = cfg.hud_font_size.clamp(10, 18);
            if cfg.hud_font_family.trim().is_empty() {
                cfg.hud_font_family = default_hud_font_family();
            }
            if let Some(g) = cfg.default_hunter_gear {
                cfg.default_hunter_gear = (1..=5).contains(&g).then_some(g);
            }
            if cfg.default_perf_mode != "Hunter" && cfg.default_perf_mode != "Performance" {
                cfg.default_perf_mode = default_perf_mode();
            }
            cfg
        })
}

fn config_cache() -> &'static std::sync::Mutex<Option<(String, GameModeConfig)>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<(String, GameModeConfig)>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

fn read_config_from_raw(raw: Option<String>) -> GameModeConfig {
    let Some(json) = raw else {
        if let Ok(mut guard) = config_cache().lock() {
            *guard = None;
        }
        return GameModeConfig::default();
    };
    if let Ok(guard) = config_cache().lock() {
        if let Some((cached_raw, cached_cfg)) = guard.as_ref() {
            if cached_raw == &json {
                return cached_cfg.clone();
            }
        }
    }
    let parsed = parse_and_normalize_config(&json).unwrap_or_default();
    if let Ok(mut guard) = config_cache().lock() {
        *guard = Some((json, parsed.clone()));
    }
    parsed
}

pub fn read_config() -> GameModeConfig {
    read_config_from_raw(registry::read_hkcu_string(H_SUPER_KEY, GAME_MODE_CFG_KEY))
}

pub fn save_config(cfg: &GameModeConfig) -> Result<(), String> {
    let json = serde_json::to_string(cfg).map_err(|e| format!("Serialize config failed: {e}"))?;
    registry::write_hkcu_string(H_SUPER_KEY, GAME_MODE_CFG_KEY, Some(&json))?;
    if let Ok(mut guard) = config_cache().lock() {
        *guard = None;
    }
    Ok(())
}

fn rules_cache() -> &'static Mutex<Option<(String, Vec<AppProfileRule>)>> {
    static CACHE: OnceLock<Mutex<Option<(String, Vec<AppProfileRule>)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn read_rules_from_raw(raw: Option<String>) -> Vec<AppProfileRule> {
    let Some(json) = raw else {
        if let Ok(mut guard) = rules_cache().lock() {
            *guard = None;
        }
        return Vec::new();
    };
    if let Ok(guard) = rules_cache().lock() {
        if let Some((cached_raw, cached_rules)) = guard.as_ref() {
            if cached_raw == &json {
                return cached_rules.clone();
            }
        }
    }
    let parsed = serde_json::from_str::<Vec<AppProfileRule>>(&json).unwrap_or_default();
    if let Ok(mut guard) = rules_cache().lock() {
        *guard = Some((json, parsed.clone()));
    }
    parsed
}

pub fn list_rules() -> Vec<AppProfileRule> {
    read_rules_from_raw(registry::read_hkcu_string(H_SUPER_KEY, "AppProfiles.Rules"))
}

pub fn save_rules(rules: &[AppProfileRule]) -> Result<(), String> {
    let json = serde_json::to_string(rules).map_err(|e| format!("Serialize rules failed: {e}"))?;
    registry::write_hkcu_string(H_SUPER_KEY, "AppProfiles.Rules", Some(&json))?;
    if let Ok(mut guard) = rules_cache().lock() {
        *guard = None;
    }
    Ok(())
}

pub fn upsert_rule(mut rule: AppProfileRule) -> Result<(), String> {
    let norm = normalize_exe_name(&rule.exe_name)
        .ok_or_else(|| "Executable name cannot be empty".to_string())?;
    rule.exe_name = norm;
    if let Some(g) = rule.hunter_gear {
        rule.hunter_gear = (1..=5).contains(&g).then_some(g);
    }
    let mut rules = list_rules();
    if let Some(existing) = rules.iter_mut().find(|r| r.exe_name == rule.exe_name) {
        *existing = rule;
    } else {
        rules.push(rule);
    }
    save_rules(&rules)
}

pub fn remove_rule(exe_name: &str) -> Result<(), String> {
    let Some(norm) = normalize_exe_name(exe_name) else {
        return Ok(());
    };
    let mut rules = list_rules();
    rules.retain(|r| r.exe_name != norm);
    save_rules(&rules)
}

pub fn list_history() -> Vec<ProcessHistoryEntry> {
    let _g = history_guard().lock();
    read_history_unlocked()
}

fn read_history_unlocked() -> Vec<ProcessHistoryEntry> {
    if let Some(json) = registry::read_hkcu_string(H_SUPER_KEY, GAME_MODE_HUD_HISTORY_KEY) {
        return serde_json::from_str::<Vec<ProcessHistoryEntry>>(&json).unwrap_or_default();
    }
    // First upgrade from legacy all-process history: seed cleanly from past HUD sessions only.
    let mut seeded: Vec<ProcessHistoryEntry> = Vec::new();
    for s in read_sessions_unlocked() {
        if !s.policy.wants_hud() {
            continue;
        }
        if let Some(ent) = seeded
            .iter_mut()
            .find(|e| e.exe_name.eq_ignore_ascii_case(&s.exe_name))
        {
            ent.enter_count = ent.enter_count.saturating_add(1);
            ent.total_secs = ent.total_secs.saturating_add(s.duration_secs);
            ent.last_seen_ms = ent.last_seen_ms.max(s.started_ms);
        } else {
            seeded.push(ProcessHistoryEntry {
                exe_name: s.exe_name,
                exe_path: String::new(),
                last_title: String::new(),
                enter_count: 1,
                total_secs: s.duration_secs,
                last_seen_ms: s.started_ms,
                last_pid: 0,
                auto_added: false,
            });
        }
    }
    seeded.sort_by(|a, b| b.last_seen_ms.cmp(&a.last_seen_ms));
    seeded
}

fn write_history_unlocked(entries: &[ProcessHistoryEntry]) {
    if let Ok(json) = serde_json::to_string(entries) {
        let _ = registry::write_hkcu_string(H_SUPER_KEY, GAME_MODE_HUD_HISTORY_KEY, Some(&json));
    }
}

pub fn clear_history() -> Result<(), String> {
    let _g = history_guard().lock();
    let _ = registry::write_hkcu_string(H_SUPER_KEY, GAME_MODE_HISTORY_KEY, Some("[]"));
    registry::write_hkcu_string(H_SUPER_KEY, GAME_MODE_HUD_HISTORY_KEY, Some("[]"))
}

pub fn remove_history_entry(exe_name: &str) -> Result<(), String> {
    let Some(norm) = normalize_exe_name(exe_name) else {
        return Ok(());
    };
    let _g = history_guard().lock();
    let mut entries = read_history_unlocked();
    entries.retain(|e| e.exe_name != norm);
    write_history_unlocked(&entries);
    Ok(())
}

pub fn list_sessions() -> Vec<GameSessionRecord> {
    let _g = history_guard().lock();
    read_sessions_unlocked()
}

fn read_sessions_unlocked() -> Vec<GameSessionRecord> {
    registry::read_hkcu_string(H_SUPER_KEY, GAME_MODE_SESSIONS_KEY)
        .and_then(|json| serde_json::from_str::<Vec<GameSessionRecord>>(&json).ok())
        .unwrap_or_default()
}

fn push_session_unlocked(rec: GameSessionRecord) {
    let mut list = read_sessions_unlocked();
    list.insert(0, rec);
    if list.len() > MAX_SESSION_RECORDS {
        list.truncate(MAX_SESSION_RECORDS);
    }
    if let Ok(json) = serde_json::to_string(&list) {
        let _ = registry::write_hkcu_string(H_SUPER_KEY, GAME_MODE_SESSIONS_KEY, Some(&json));
    }
}

pub fn clear_sessions() -> Result<(), String> {
    let _g = history_guard().lock();
    registry::write_hkcu_string(H_SUPER_KEY, GAME_MODE_SESSIONS_KEY, Some("[]"))
}

pub fn read_live_status() -> ActiveGameStatus {
    if !crate::reactor::is_window_only_mode() {
        if let Ok(s) = session_lock().lock() {
            return snapshot_live_status(&s);
        }
    }
    registry::read_hkcu_string(H_SUPER_KEY, GAME_MODE_LIVE_KEY)
        .and_then(|json| serde_json::from_str::<ActiveGameStatus>(&json).ok())
        .unwrap_or_default()
}

fn snapshot_live_status(s: &ActiveSession) -> ActiveGameStatus {
    let etw_status = if s.exe.is_some() {
        crate::features::game_fps_etw::current_status().as_label()
    } else {
        crate::features::game_fps_etw::EtwStatus::Stopped.as_label()
    };
    ActiveGameStatus {
        generation: s.generation,
        active_exe: s.exe.clone(),
        active_pid: (s.pid != 0).then_some(s.pid),
        active_hwnd: (s.hwnd != 0).then_some(s.hwnd),
        policy: s.policy,
        applied_profile_name: s.applied_profile_name.clone(),
        applied_mode: s.applied_mode.clone(),
        applied_gear: s.applied_gear,
        hud_wanted: s.hud_wanted,
        etw_wanted: s.etw_wanted,
        etw_status,
        in_grace_period: s.in_grace,
        waiting_for_fullscreen: s.exe.is_some()
            && s.policy.is_some_and(|p| p.wants_hud())
            && !s.hud_unlocked
            && !s.hud_wanted,
        last_trimmed_mib: s.last_trimmed_mib,
        throttled_proc_count: s.throttled_proc_count,
        status_note: s.note.clone(),
    }
}

fn persist_live_status(s: &ActiveSession) {
    let live = snapshot_live_status(s);
    if let Ok(json) = serde_json::to_string(&live) {
        let _ = registry::write_hkcu_string(H_SUPER_KEY, GAME_MODE_LIVE_KEY, Some(&json));
    }
}

/// Re-writes `GameMode.LiveStatus` from the daemon's in-memory session and current ETW state.
pub fn refresh_live_status() {
    if crate::reactor::is_window_only_mode() {
        return;
    }
    if let Ok(s) = session_lock().lock() {
        persist_live_status(&s);
    }
}

fn clear_live_status() {
    let empty = ActiveGameStatus::default();
    if let Ok(json) = serde_json::to_string(&empty) {
        let _ = registry::write_hkcu_string(H_SUPER_KEY, GAME_MODE_LIVE_KEY, Some(&json));
    }
}

pub fn read_state() -> AppProfilesState {
    let live = read_live_status();
    AppProfilesState {
        enabled: is_enabled(),
        active_exe: live.active_exe.clone(),
        rules: list_rules(),
        profiles: list_profiles(),
        config: read_config(),
        live,
    }
}

pub fn find_matching_rule<'a>(
    rules: &'a [AppProfileRule],
    exe: &str,
) -> Option<&'a AppProfileRule> {
    let lower = exe.to_ascii_lowercase();
    rules
        .iter()
        .find(|r| r.exe_name.eq_ignore_ascii_case(&lower))
}

/// Resolves the effective performance mode & optional Hunter gear for a rule given global config.
pub fn resolve_rule_perf(
    rule: &AppProfileRule,
    cfg: &GameModeConfig,
) -> (Option<String>, Option<u8>) {
    if !rule.policy.wants_perf() {
        return (None, None);
    }
    let hunter_ok = performance_mode::is_hunter_supported();
    let mode = rule
        .performance_mode
        .clone()
        .unwrap_or_else(|| cfg.default_perf_mode.clone());
    let effective_mode = if mode.eq_ignore_ascii_case("Hunter") && !hunter_ok {
        "Performance".to_string()
    } else if mode.eq_ignore_ascii_case("Smart") {
        "Smart".to_string()
    } else if mode.eq_ignore_ascii_case("Performance") {
        "Performance".to_string()
    } else {
        "Hunter".to_string()
    };
    let effective_gear = if effective_mode == "Hunter" {
        rule.hunter_gear.or(cfg.default_hunter_gear)
    } else {
        None
    };
    (Some(effective_mode), effective_gear)
}

pub fn make_default_rule(
    exe_name: String,
    policy: ProcessPolicy,
    display_name: Option<String>,
    _highest_hz: Option<u32>,
) -> AppProfileRule {
    let cfg = read_config();
    let perf = if policy.wants_perf() {
        Some(if performance_mode::is_hunter_supported() {
            cfg.default_perf_mode.clone()
        } else {
            "Performance".to_string()
        })
    } else {
        None
    };
    AppProfileRule {
        exe_name: normalize_exe_name(&exe_name).unwrap_or(exe_name),
        policy,
        profile_id: None, // Follow global default optimization profile
        performance_mode: perf,
        hunter_gear: None,
        turbo_mode: policy.wants_perf().then(|| "gaming".into()),
        refresh_hz: None,
        color_mode: None,
        etw_enabled: policy != ProcessPolicy::Ignore && policy != ProcessPolicy::PerfOnly,
        display_name: display_name.filter(|s| !s.trim().is_empty()),
        auto_added: false,
    }
}

/// Records only processes that actually displayed the Game Mode HUD overlay so the user can
/// toggle them between whitelist (ON) and blacklist (OFF) without foreground-app clutter.
fn record_hud_shown_process(exe: &str, exe_path: &str, title: &str, pid: u32, auto_added: bool) {
    let cfg = read_config();
    if !cfg.record_history || is_ignored_shell_exe(exe) {
        return;
    }
    let now = now_ms();
    let _g = history_guard().lock();
    let mut entries = read_history_unlocked();
    if let Some(ent) = entries
        .iter_mut()
        .find(|e| e.exe_name.eq_ignore_ascii_case(exe))
    {
        ent.enter_count = ent.enter_count.saturating_add(1);
        ent.last_seen_ms = now;
        ent.last_pid = pid;
        if !exe_path.is_empty() {
            ent.exe_path = exe_path.to_string();
        }
        if !title.trim().is_empty() {
            ent.last_title = title.trim().chars().take(80).collect();
        }
        if auto_added {
            ent.auto_added = true;
        }
    } else {
        entries.push(ProcessHistoryEntry {
            exe_name: exe.to_string(),
            exe_path: exe_path.to_string(),
            last_title: title.trim().chars().take(80).collect(),
            enter_count: 1,
            total_secs: 0,
            last_seen_ms: now,
            last_pid: pid,
            auto_added,
        });
    }
    entries.sort_by(|a, b| b.last_seen_ms.cmp(&a.last_seen_ms));
    if entries.len() > MAX_HISTORY_ENTRIES {
        entries.truncate(MAX_HISTORY_ENTRIES);
    }
    write_history_unlocked(&entries);
}

fn add_hud_history_duration(exe: &str, secs: u64) {
    if secs == 0 || exe.is_empty() {
        return;
    }
    let _g = history_guard().lock();
    let mut entries = read_history_unlocked();
    if let Some(ent) = entries
        .iter_mut()
        .find(|e| e.exe_name.eq_ignore_ascii_case(exe))
    {
        ent.total_secs = ent.total_secs.saturating_add(secs);
        write_history_unlocked(&entries);
    }
}

fn format_reclaimed_memory(mib: f64) -> String {
    if mib >= 1024.0 {
        format!("{:.2} GB", mib / 1024.0)
    } else if mib >= 1.0 {
        format!("{:.0} MB", mib)
    } else {
        "已完成整理".into()
    }
}

fn coord_state() -> &'static (Mutex<(VecDeque<CoordEvent>, bool)>, Condvar) {
    static COORD: OnceLock<(Mutex<(VecDeque<CoordEvent>, bool)>, Condvar)> = OnceLock::new();
    COORD.get_or_init(|| (Mutex::new((VecDeque::new(), false)), Condvar::new()))
}

// Started under WATCHER_LIFECYCLE. Enqueuing from a callback never starts a thread.
fn start_coordinator() -> bool {
    let mut handle = COORD_THREAD.lock().unwrap_or_else(|e| e.into_inner());
    if handle.as_ref().is_some_and(|h| !h.is_finished()) {
        return true;
    }
    if let Some(old) = handle.take() {
        let _ = old.join();
    }
    let (lock, _) = coord_state();
    let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
    queue.0.clear();
    queue.1 = true;
    let spawned = std::thread::Builder::new()
        .name("md-game-coord".into())
        .spawn(|| loop {
            let ev = {
                let (lock, cvar) = coord_state();
                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if !g.1 || WATCHER_STOP.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Some(event) = g.0.pop_front() {
                        break event;
                    }
                    g = cvar.wait(g).unwrap_or_else(|e| e.into_inner());
                }
            };
            match ev {
                CoordEvent::Foreground {
                    hwnd_raw,
                    allow_arm,
                } => {
                    let hwnd = windows::Win32::Foundation::HWND(hwnd_raw as *mut _);
                    on_foreground_eval(hwnd, allow_arm);
                }
                CoordEvent::GraceExpired(gen) => {
                    let still_grace = session_lock()
                        .lock()
                        .ok()
                        .is_some_and(|s| s.in_grace && s.grace_gen == gen);
                    if still_grace {
                        restore_baseline_if_active();
                    }
                }
                CoordEvent::FsRecheckTick => {
                    let dead_waiting = session_lock()
                        .lock()
                        .ok()
                        .and_then(|s| s.exe.as_ref().map(|_| s.pid))
                        .is_some_and(|p| p != 0 && !is_process_alive(p));
                    if dead_waiting {
                        cancel_fs_recheck();
                        restore_baseline_if_active();
                    } else {
                        let fg = unsafe {
                            windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow()
                        };
                        on_foreground_eval(fg, false);
                    }
                }
                CoordEvent::ThrottleMaintenanceTick => {
                    handle_throttle_maintenance_tick();
                }
                CoordEvent::ProcessExited(pid, generation) => {
                    let matches = session_lock()
                        .lock()
                        .ok()
                        .is_some_and(|s| matches_exit(&s, pid, generation));
                    if matches {
                        logger::info(&format!(
                            "Game Mode exit monitor: tracked process pid={pid} exited"
                        ));
                        restore_baseline_if_active();
                    }
                }
                CoordEvent::PowerChanged => {
                    handle_power_source_change_inner();
                }
                CoordEvent::ManualOverride(field) => {
                    handle_manual_override_inner(field);
                }
                CoordEvent::SyncConfig => {
                    let fg =
                        unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
                    on_foreground_eval(fg, true);
                    reevaluate_active_session(fg);
                }
                CoordEvent::ReconcileGpuOc => {
                    reconcile_active_session_gpu_oc_inner();
                }
            }
        });
    match spawned {
        Ok(thread) => {
            *handle = Some(thread);
            true
        }
        Err(e) => {
            queue.1 = false;
            logger::error(&format!("Game coordinator failed to start: {e}"));
            false
        }
    }
}

fn matches_exit(s: &ActiveSession, pid: u32, generation: u64) -> bool {
    pid > 4 && s.exe.is_some() && s.pid == pid && s.generation == generation
}

pub fn notify_process_exited(pid: u32, generation: u64) {
    enqueue_coord_event(CoordEvent::ProcessExited(pid, generation));
}

pub fn notify_manual_override(field: ManualOverrideField) {
    if crate::reactor::is_window_only_mode() {
        return;
    }
    enqueue_coord_event(CoordEvent::ManualOverride(field));
}

fn enqueue_coord_event(ev: CoordEvent) {
    let (lock, cvar) = coord_state();
    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
    if !g.1 || WATCHER_STOP.load(Ordering::SeqCst) {
        return;
    }
    match ev {
        CoordEvent::Foreground {
            hwnd_raw,
            allow_arm,
        } => {
            let mut merged_arm = allow_arm;
            g.0.retain(|existing| {
                if let CoordEvent::Foreground { allow_arm: ea, .. } = existing {
                    merged_arm |= *ea;
                    false
                } else {
                    true
                }
            });
            g.0.push_back(CoordEvent::Foreground {
                hwnd_raw,
                allow_arm: merged_arm,
            });
        }
        CoordEvent::FsRecheckTick => {
            if g.0.iter().any(|e| matches!(e, CoordEvent::FsRecheckTick)) {
                return;
            }
            g.0.push_back(ev);
        }
        CoordEvent::ThrottleMaintenanceTick => {
            if g.0
                .iter()
                .any(|e| matches!(e, CoordEvent::ThrottleMaintenanceTick))
            {
                return;
            }
            g.0.push_back(ev);
        }
        CoordEvent::GraceExpired(_) => {
            g.0.retain(|e| !matches!(e, CoordEvent::GraceExpired(_)));
            g.0.push_back(ev);
        }
        CoordEvent::PowerChanged => {
            if g.0.iter().any(|e| matches!(e, CoordEvent::PowerChanged)) {
                return;
            }
            g.0.push_back(ev);
        }
        CoordEvent::ManualOverride(field) => {
            if g.0
                .iter()
                .any(|e| matches!(e, CoordEvent::ManualOverride(f) if *f == field))
            {
                return;
            }
            g.0.push_back(ev);
        }
        CoordEvent::SyncConfig => {
            if g.0.iter().any(|e| matches!(e, CoordEvent::SyncConfig)) {
                return;
            }
            g.0.push_back(ev);
        }
        CoordEvent::ReconcileGpuOc => {
            if g.0.iter().any(|e| matches!(e, CoordEvent::ReconcileGpuOc)) {
                return;
            }
            g.0.push_back(ev);
        }
        CoordEvent::ProcessExited(_, _) => {
            g.0.push_back(ev);
        }
    }
    cvar.notify_one();
}

fn capture_fresh_baseline() -> Result<SavedBaseline, String> {
    // Device values are captured lazily on each field's first acquisition,
    // outside ACTIVE_SESSION. Preserve unresolved items from an earlier exit.
    let journal = RecoveryJournal::load()?.unwrap_or_default();
    if journal.game_pid != 0 {
        return Err("Existing game recovery owner has not been reconciled".into());
    }
    Ok(SavedBaseline {
        journal,
        ..Default::default()
    })
}

fn retry_inactive_recovery() {
    match RecoveryJournal::load() {
        Ok(Some(mut j)) if j.game_pid == 0 => {
            if let Err(e) = j.finish() {
                logger::warn(&format!("Game recovery still pending: {e}"));
            }
        }
        Err(e) => logger::warn(&format!("Cannot load game recovery: {e}")),
        _ => {}
    }
}

/// Used by the tray and by the separate startup helper. A stale live-status
/// display alone must not replay boot defaults on top of a running game's data.
pub fn protect_game_settings() -> bool {
    if session_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .exe
        .is_some()
    {
        return true;
    }
    match RecoveryJournal::load() {
        Ok(Some(j)) => j.blocks_automatic_replay(),
        Ok(None) => false,
        Err(_) => true,
    }
}

/// Serialize automatic boot / resume writes with acquisition of the first game
/// baseline, even when the --apply-startup helper is in another process.
pub(crate) fn automatic_settings_guard() -> Option<crate::native::named_mutex::Guard> {
    if protect_game_settings() {
        return None;
    }
    let guard = crate::native::named_mutex::Guard::acquire(GAME_SETTINGS_MUTEX, 5000).ok()?;
    (!protect_game_settings()).then_some(guard)
}

/// Run once, before either the boot helper or the foreground hook can write.
/// Even though a process may still be running, its PID could have been reused.
pub fn reconcile_recovery_journal_on_startup() {
    static STARTUP: std::sync::Once = std::sync::Once::new();
    if crate::reactor::is_window_only_mode() {
        return;
    }
    STARTUP.call_once(|| {
        if let Err(e) = crate::features::gpu_oc::recover_pending_offsets() {
            logger::warn(&format!("GPU rollback still pending: {e}"));
        }
        let mut j = match RecoveryJournal::load() {
            Ok(Some(j)) => j,
            Ok(None) => {
                game_tuning::restore_orphaned_xbox_baseline();
                return;
            }
            Err(e) => {
                logger::warn(&format!("Preserving unreadable game recovery journal: {e}"));
                return;
            }
        };
        let pid = j.game_pid;
        let alive = j.matches_process(is_process_alive(pid), process_creation_time(pid));
        let generation = next_generation();
        let exe = if j.game_exe.is_empty() {
            registry::read_hkcu_string(H_SUPER_KEY, GAME_MODE_LIVE_KEY)
                .and_then(|raw| serde_json::from_str::<ActiveGameStatus>(&raw).ok())
                .filter(|live| live.active_pid == Some(pid))
                .and_then(|live| live.active_exe)
                .unwrap_or_else(|| format!("pid-{pid}"))
        } else {
            j.game_exe.clone()
        };
        if let Err(e) = j.bind(pid, &exe, generation) {
            logger::warn(&format!("Cannot claim game recovery journal: {e}"));
            return;
        }
        if !alive || !is_enabled() {
            game_tuning::restore_orphaned_xbox_baseline();
            if let Err(e) = j.finish() {
                logger::warn(&format!("Game recovery remains pending: {e}"));
            }
            clear_live_status();
            return;
        }

        // The next foreground evaluation fills in the HWND, HUD and process
        // tuning. The original baselines already belong to this coordinator.
        let policy = find_matching_rule(&list_rules(), &exe).map(|r| r.policy);
        let mut s = session_lock().lock().unwrap_or_else(|e| e.into_inner());
        *s = ActiveSession {
            exe: Some(exe),
            pid,
            generation,
            policy,
            applied_mode: j.applied_mode(),
            applied_gear: j.applied_gear(),
            started_ms: now_ms(),
            baseline: Some(SavedBaseline {
                journal: j,
                ..Default::default()
            }),
            ..Default::default()
        };
        persist_live_status(&s);
        logger::info(&format!(
            "Adopted game recovery journal for running pid={pid}"
        ));
    });
}

fn reconcile_active_session_gpu_oc_inner() {
    reconcile_hardware(|journal, _, wants_perf| journal.sync_gpu(wants_perf).err());
}

fn handle_manual_override_inner(field: ManualOverrideField) {
    let has_session = session_lock()
        .lock()
        .ok()
        .is_some_and(|s| s.baseline.is_some());
    if !has_session {
        return;
    }
    reconcile_hardware(|journal, _, _| {
        let res = match field {
            ManualOverrideField::PerformanceMode => journal.relinquish_performance(),
            ManualOverrideField::RefreshRate => journal.relinquish_refresh(),
        };
        res.err()
    });
    crate::reactor::notify_ui_refresh_only();
}

fn handle_throttle_maintenance_tick() {
    let active = {
        let s = session_lock().lock().unwrap_or_else(|e| e.into_inner());
        match s.baseline.as_ref() {
            Some(b) if s.pid > 4 && b.runtime.bg_throttle_tier > 0 => {
                Some((s.pid, s.generation, b.runtime.bg_throttle_tier))
            }
            _ => None,
        }
    };
    let Some((pid, generation, tier)) = active else {
        cancel_throttle_maint();
        return;
    };
    if !is_process_alive(pid) {
        cancel_throttle_maint();
        return;
    }
    let whitelisted_exes: Vec<String> = list_rules()
        .into_iter()
        .filter(|r| r.policy != ProcessPolicy::Ignore)
        .map(|r| r.exe_name)
        .collect();
    let count = game_tuning::apply_or_update_background_throttling(pid, tier, &whitelisted_exes);
    let mut s = session_lock().lock().unwrap_or_else(|e| e.into_inner());
    if matches_exit(&s, pid, generation) {
        let changed = s.throttled_proc_count != count;
        s.throttled_proc_count = count;
        if let Some(b) = &mut s.baseline {
            b.runtime.bg_throttled_count = count;
        }
        if changed {
            persist_live_status(&s);
        }
    }
}

fn reconcile_hardware(sync: impl FnOnce(&mut RecoveryJournal, &str, bool) -> Option<String>) {
    let state = {
        let s = session_lock().lock().unwrap_or_else(|e| e.into_inner());
        s.baseline.as_ref().map(|b| {
            (
                s.generation,
                s.exe.clone().unwrap_or_default(),
                s.policy.is_some_and(|p| p.wants_perf()),
                b.journal.clone(),
            )
        })
    };
    let Some((generation, exe, wants_perf, mut journal)) = state else {
        retry_inactive_recovery();
        return;
    };
    let note = sync(&mut journal, &exe, wants_perf);
    if let Some(e) = &note {
        logger::warn(&format!("Game hardware reconciliation deferred: {e}"));
    }
    let mut s = session_lock().lock().unwrap_or_else(|e| e.into_inner());
    if s.generation == generation {
        s.applied_mode = journal.applied_mode();
        s.applied_gear = journal.applied_gear();
        s.note = note;
        if let Some(b) = &mut s.baseline {
            b.journal = journal;
        }
        persist_live_status(&s);
    }
}

fn apply_rule(
    rule: &AppProfileRule,
    pid: u32,
    hwnd_raw: isize,
    exe_path: &str,
    title: &str,
    hud_ready: bool,
) {
    apply_rule_inner(rule, pid, hwnd_raw, exe_path, title, hud_ready, false);
}

fn apply_rule_inner(
    rule: &AppProfileRule,
    pid: u32,
    hwnd_raw: isize,
    exe_path: &str,
    title: &str,
    hud_ready: bool,
    force_reconcile: bool,
) {
    let cfg = read_config();
    if rule.policy == ProcessPolicy::Ignore {
        cancel_grace_timer();
        restore_baseline_if_active();
        return;
    }

    let profiles = list_profiles();
    let prof = resolve_rule_profile(rule, &cfg, &profiles);

    let (
        need_perf_apply,
        already_same,
        is_new_session,
        hwnd_changed_only,
        need_arm_exit_watch,
        hud_unlocked_now,
        hud_wanted,
        etw_wanted,
        prev_pid,
        generation,
        win_key_locked,
        prev_session,
        prev_rec,
        mut working_baseline,
    ) = {
        let mut s = session_lock().lock().unwrap_or_else(|e| e.into_inner());
        let prev_session = s.clone();
        s.in_grace = false;
        s.grace_gen = next_grace_gen();
        let prev_pid = s.pid;
        let new_game = s.exe.as_deref() != Some(rule.exe_name.as_str()) || s.pid != pid;
        let prev_rec = (new_game && s.exe.is_some()).then(|| GameSessionRecord {
            exe_name: s.exe.clone().unwrap_or_default(),
            policy: s.policy.unwrap_or(ProcessPolicy::Game),
            applied_mode: s.applied_mode.clone(),
            applied_gear: s.applied_gear,
            etw_active: s.etw_wanted,
            started_ms: s.started_ms,
            duration_secs: now_ms().saturating_sub(s.started_ms) / 1000,
            note: s.note.clone(),
        });
        let hwnd_changed_only = !new_game && s.hwnd != hwnd_raw;
        let changed_policy = s.policy != Some(rule.policy);
        let changed_profile = s.applied_profile_id.as_deref() != Some(prof.id.as_str());
        let prev_unlocked = !new_game && s.hud_unlocked;
        let unlocked = prev_unlocked || hud_ready || !cfg.wait_fullscreen_for_hud;
        let just_unlocked = !prev_unlocked && unlocked;
        let hud_wanted = cfg.hud_enabled && rule.policy.wants_hud() && unlocked;
        let etw_wanted = cfg.etw_enabled && rule.etw_enabled && rule.policy.wants_hud() && unlocked;
        let need_perf = rule.policy.wants_perf()
            && (force_reconcile
                || new_game
                || changed_policy
                || changed_profile
                || s.baseline.is_none());
        let already_same = !new_game
            && !changed_policy
            && !changed_profile
            && !just_unlocked
            && !force_reconcile
            && !need_perf;
        let need_arm_exit_watch = new_game || s.generation == 0;
        if need_arm_exit_watch {
            s.generation = next_generation();
        }
        if new_game {
            s.last_trimmed_mib = None;
            s.throttled_proc_count = 0;
            s.applied_mode = None;
            s.applied_gear = None;
            s.note = None;
            s.started_ms = now_ms();
        }
        s.exe = Some(rule.exe_name.clone());
        s.pid = pid;
        s.hwnd = hwnd_raw;
        s.policy = Some(rule.policy);
        s.hud_unlocked = unlocked;
        s.hud_wanted = hud_wanted;
        s.etw_wanted = etw_wanted;
        persist_live_status(&s);
        let win_key_locked = s
            .baseline
            .as_ref()
            .is_some_and(|b| b.runtime.win_key_locked);
        (
            need_perf,
            already_same,
            new_game,
            hwnd_changed_only,
            need_arm_exit_watch,
            just_unlocked,
            hud_wanted,
            etw_wanted,
            prev_pid,
            s.generation,
            win_key_locked,
            prev_session,
            prev_rec,
            s.baseline.clone(),
        )
    };

    cancel_grace_timer();
    if need_arm_exit_watch {
        arm_game_exit_watch(pid, generation, process_creation_time(pid));
    }

    if already_same {
        if rule.policy.wants_perf() {
            if hwnd_changed_only && win_key_locked {
                let _ = game_tuning::set_game_win_key_lock(true, hwnd_raw);
            }
            if prof.force_english_ime {
                let _ = game_tuning::switch_game_window_to_english_ime(hwnd_raw);
            }
        }
        crate::ui::game_hud::notify_sync();
        return;
    }

    let rollback_session = |prev: ActiveSession| {
        let restore_watch = {
            let mut s = session_lock().lock().unwrap_or_else(|e| e.into_inner());
            if !matches_exit(&s, pid, generation) {
                return;
            }
            let watch = prev.exe.as_ref().map(|_| (prev.pid, prev.generation));
            *s = prev;
            persist_live_status(&s);
            watch
        };
        if let Some((old_pid, old_gen)) = restore_watch {
            arm_game_exit_watch(old_pid, old_gen, process_creation_time(old_pid));
        } else {
            disarm_game_exit_watch();
        }
        crate::reactor::notify_game_session_changed();
        crate::ui::game_hud::notify_sync();
    };

    let mut note: Option<String> = None;
    let mut applied_mode: Option<String> = None;
    let mut applied_gear: Option<u8> = None;
    let applied_profile_name = Some(prof.name.clone());
    let applied_profile_id = Some(prof.id.clone());
    let mut launched_trim_tier: u8 = 0;
    let mut throttled_count: usize = 0;
    if need_perf_apply && working_baseline.is_none() {
        match capture_fresh_baseline() {
            Ok(base) => working_baseline = Some(base),
            Err(e) => {
                logger::warn(&format!("Cannot safely begin game overrides: {e}"));
                rollback_session(prev_session);
                return;
            }
        }
    }
    let mut updated_base = working_baseline;
    if let Some(base) = updated_base.as_mut() {
        if !session_lock()
            .lock()
            .is_ok_and(|s| matches_exit(&s, pid, generation))
        {
            return;
        }
        if let Err(e) = base.journal.bind(pid, &rule.exe_name, generation) {
            logger::warn(&format!(
                "Deferring game changes without durable ownership: {e}"
            ));
            rollback_session(prev_session);
            return;
        }
        if !rule.policy.wants_perf() {
            cancel_throttle_maint();
            game_tuning::restore_runtime_baseline(&base.runtime);
            base.runtime = Default::default();
            note = base.journal.sync(None);
        }
    }

    if let Some(rec) = prev_rec {
        record_session_record(rec);
    }

    if hud_wanted && (is_new_session || hud_unlocked_now) {
        record_hud_shown_process(&rule.exe_name, exe_path, title, pid, rule.auto_added);
    }
    if need_perf_apply {
        let Some(ref mut base) = updated_base else {
            return;
        };
        note = base.journal.sync(Some((&prof, rule)));
        applied_mode = base.journal.applied_mode();
        applied_gear = base.journal.applied_gear();

        // 6. Process priority + EcoQoS off + elevated I/O + optional P-core soft pinning
        if let Some(ref old_pb) = base.runtime.proc_boost {
            if old_pb.pid != pid || (!prof.boost_priority && !prof.pin_game_p_cores) {
                game_tuning::restore_process_boost(old_pb);
                base.runtime.proc_boost = None;
            }
        }
        if (prof.boost_priority || prof.pin_game_p_cores) && base.runtime.proc_boost.is_none() {
            base.runtime.proc_boost =
                game_tuning::apply_process_boost(pid, prof.boost_priority, prof.pin_game_p_cores);
        }

        // 7. High-resolution timer (0.5 ms)
        if prof.high_res_timer {
            if !base.runtime.timer_raised {
                base.runtime.timer_raised = game_tuning::set_high_res_timer(true);
            }
        } else if base.runtime.timer_raised && game_tuning::set_high_res_timer(false) {
            base.runtime.timer_raised = false;
        }

        // 8. Background / system process throttling
        if prof.bg_throttle_tier != base.runtime.bg_throttle_tier || prev_pid != pid {
            if prof.bg_throttle_tier > 0 {
                let whitelisted_exes: Vec<String> = list_rules()
                    .into_iter()
                    .filter(|r| r.policy != ProcessPolicy::Ignore)
                    .map(|r| r.exe_name)
                    .collect();
                let count = game_tuning::apply_or_update_background_throttling(
                    pid,
                    prof.bg_throttle_tier,
                    &whitelisted_exes,
                );
                base.runtime.bg_throttle_tier = prof.bg_throttle_tier;
                base.runtime.bg_throttled_count = count;
                throttled_count = count;
            } else {
                if base.runtime.bg_throttle_tier > 0 || base.runtime.bg_throttled_count > 0 {
                    game_tuning::release_background_throttling();
                }
                base.runtime.bg_throttle_tier = 0;
                base.runtime.bg_throttled_count = 0;
                throttled_count = 0;
            }
        } else {
            throttled_count = base.runtime.bg_throttled_count;
        }
        if prof.bg_throttle_tier > 0 {
            schedule_throttle_maint();
        } else {
            cancel_throttle_maint();
        }

        // 8b. ISLC-style standby memory guard during long sessions
        if prof.auto_standby_guard {
            if !base.runtime.standby_guard_active || prev_pid != pid {
                base.runtime.standby_guard_active = game_tuning::set_standby_guard(true, pid);
            }
        } else if base.runtime.standby_guard_active {
            game_tuning::set_standby_guard(false, 0);
            base.runtime.standby_guard_active = false;
        }

        // 9. Immediate background launch memory trim (only on new session / new game PID)
        let trim_tier = prof.effective_memory_trim_tier();
        if trim_tier > 0 && (is_new_session || prev_pid != pid) {
            launched_trim_tier = trim_tier;
            let exe_for_cb = rule.exe_name.clone();
            let show_osd_cb = is_new_session && cfg.launch_osd_enabled;
            let throttled_for_cb = throttled_count;
            game_tuning::spawn_launch_memory_trim(pid, trim_tier, move |rep| {
                let still_same = if let Ok(mut s) = session_lock().lock() {
                    if s.exe.as_deref() == Some(exe_for_cb.as_str())
                        && matches_exit(&s, pid, generation)
                    {
                        s.last_trimmed_mib = Some(rep.reclaimed_mib);
                        persist_live_status(&s);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if still_same {
                    crate::reactor::notify_ui_refresh_only();
                    if show_osd_cb {
                        let mem_part = if rep.reclaimed_mib >= 1.0 {
                            format!("已释放 {} 内存", format_reclaimed_memory(rep.reclaimed_mib))
                        } else if !rep.note.is_empty() && rep.note != "Completed" {
                            "性能已就绪".to_string()
                        } else {
                            "内存已整理".to_string()
                        };
                        let sub = if throttled_for_cb > 0 {
                            format!("{mem_part} · 限流 {throttled_for_cb} 个后台进程，提升游戏体验")
                        } else {
                            format!("已优化性能 · {mem_part}，提升游戏体验")
                        };
                        crate::ui::osd_window::post_popup_sized(
                            crate::ui::osd_window::PopupIcon::GameMode,
                            "游戏模式已启动",
                            Some(sub),
                            None,
                            Some(300.0),
                        );
                    }
                }
            });
        }

        // 10. Suppress desktop toast notifications during gameplay (MPO-friendly)
        if prof.suppress_notifications {
            if !base.runtime.notifications_suppressed {
                base.runtime.notifications_suppressed =
                    game_tuning::set_suppress_notifications(true);
            }
        } else if base.runtime.notifications_suppressed {
            game_tuning::set_suppress_notifications(false);
            base.runtime.notifications_suppressed = false;
        }

        // 11. Prevent sleep / display dim (unified via keep_awake::set_game_override)
        if prof.keep_awake {
            if !base.runtime.keep_awake_applied {
                base.runtime.keep_awake_applied = game_tuning::set_game_keep_awake(true);
            }
        } else if base.runtime.keep_awake_applied {
            game_tuning::set_game_keep_awake(false);
            base.runtime.keep_awake_applied = false;
        }

        // 12. Switch IME to English mode
        if prof.force_english_ime {
            let _ = game_tuning::switch_game_window_to_english_ime(hwnd_raw);
        }

        // 13. Foreground Win-key lock
        if prof.lock_win_key {
            base.runtime.win_key_locked = game_tuning::set_game_win_key_lock(true, hwnd_raw);
        } else if base.runtime.win_key_locked {
            game_tuning::set_game_win_key_lock(false, 0);
            base.runtime.win_key_locked = false;
        }

        // 14. On-demand Xbox Game Bar / quick-screenshot capture lifecycle
        if prof.xbox_on_demand_mode > 0 {
            if base.runtime.xbox_on_demand_mode != prof.xbox_on_demand_mode {
                let (eff_mode, _) =
                    game_tuning::apply_xbox_on_demand_enter(prof.xbox_on_demand_mode);
                if eff_mode > 0 {
                    base.runtime.xbox_on_demand_mode = eff_mode;
                }
            }
        } else if base.runtime.xbox_on_demand_mode > 0 {
            let _ =
                game_tuning::apply_xbox_on_demand_exit_restore(base.runtime.xbox_on_demand_mode);
            base.runtime.xbox_on_demand_mode = 0;
        }
    } else if let Some(base) = updated_base.as_ref().filter(|_| rule.policy.wants_perf()) {
        if base.runtime.win_key_locked {
            let _ = game_tuning::set_game_win_key_lock(true, hwnd_raw);
        }
        // Re-apply English IME when splash window transitions to the actual fullscreen HWND.
        if prof.force_english_ime {
            let _ = game_tuning::switch_game_window_to_english_ime(hwnd_raw);
        }
    }

    let perf_ok = updated_base
        .as_ref()
        .is_some_and(|b| b.journal.applied_mode().is_some());
    let runtime_ok = updated_base
        .as_ref()
        .is_some_and(SavedBaseline::has_any_runtime_applied);
    {
        let mut s = session_lock().lock().unwrap_or_else(|e| e.into_inner());
        if !matches_exit(&s, pid, generation) {
            return;
        }
        s.baseline = updated_base;
        s.applied_profile_id = applied_profile_id;
        s.applied_profile_name = rule.policy.wants_perf().then(|| prof.name.clone());
        if need_perf_apply || !rule.policy.wants_perf() {
            s.applied_mode = applied_mode.clone();
            s.applied_gear = applied_gear;
            s.throttled_proc_count = throttled_count;
            s.note = note.clone();
        }
        persist_live_status(&s);
    }

    logger::info(&format!(
        "Game Mode activated for {} (pid={pid}, policy={:?}, profile={applied_profile_name:?}, perf_ok={perf_ok}, runtime_ok={runtime_ok}, mode={applied_mode:?}, gear={applied_gear:?}, hud={hud_wanted}, etw={etw_wanted}, throttled={throttled_count})",
        rule.exe_name, rule.policy
    ));
    if is_new_session && cfg.launch_osd_enabled {
        let subtitle = if rule.policy.wants_perf() {
            if launched_trim_tier > 0 {
                if perf_ok || runtime_ok {
                    "已优化性能，正在释放后台内存…".to_string()
                } else {
                    "正在释放后台内存…".to_string()
                }
            } else if throttled_count > 0 {
                format!("已优化性能 · 限流 {throttled_count} 个后台进程，提升游戏体验")
            } else if perf_ok || runtime_ok {
                "已优化性能，提升游戏体验".to_string()
            } else {
                note.clone()
                    .unwrap_or_else(|| "监控已就绪（当前条件未切换性能档位）".to_string())
            }
        } else {
            "监控悬浮窗已就绪".to_string()
        };
        crate::ui::osd_window::post_popup_sized(
            crate::ui::osd_window::PopupIcon::GameMode,
            "游戏模式已启动",
            Some(subtitle),
            None,
            Some(290.0),
        );
    }
    if is_new_session {
        crate::reactor::notify_game_session_changed();
    }
    crate::ui::game_hud::notify_sync();
}

fn restore_baseline_if_active() {
    end_session(false);
}

fn record_session_record(rec: GameSessionRecord) {
    if !rec.exe_name.is_empty() && rec.duration_secs > 0 {
        if rec.policy.wants_hud() {
            add_hud_history_duration(&rec.exe_name, rec.duration_secs);
        }
        let _g = history_guard().lock();
        push_session_unlocked(rec);
    }
}

fn next_grace_gen() -> u64 {
    static NEXT_GRACE_GEN: AtomicU64 = AtomicU64::new(1);
    NEXT_GRACE_GEN.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn active_game_pid() -> Option<u32> {
    session_lock()
        .lock()
        .ok()
        .and_then(|s| s.exe.as_ref().map(|_| s.pid))
        .filter(|&pid| pid > 4)
}

fn end_session(handoff: bool) {
    cancel_grace_timer();
    cancel_throttle_maint();
    disarm_game_exit_watch();
    let ended = {
        let mut s = match session_lock().lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if s.exe.is_none() {
            return;
        }
        let rec = GameSessionRecord {
            exe_name: s.exe.clone().unwrap_or_default(),
            policy: s.policy.unwrap_or(ProcessPolicy::Game),
            applied_mode: s.applied_mode.clone(),
            applied_gear: s.applied_gear,
            etw_active: s.etw_wanted,
            started_ms: s.started_ms,
            duration_secs: now_ms().saturating_sub(s.started_ms) / 1000,
            note: s.note.clone(),
        };
        let baseline = s.baseline.take();
        *s = ActiveSession::default();
        persist_live_status(&s);
        (rec, baseline)
    };

    let (rec, baseline) = ended;
    record_session_record(rec);

    crate::ui::game_hud::notify_sync();

    let flushed_exit = if let Some(mut base) = baseline {
        logger::info("Game Mode deactivated; restoring confirmed settings");
        game_tuning::restore_runtime_baseline(&base.runtime);
        if handoff
            && base.journal.matches_process(
                is_process_alive(base.journal.game_pid),
                process_creation_time(base.journal.game_pid),
            )
        {
            // Acknowledged hot restart is not a game exit. Leave the durable
            // baseline and manual flags for the successor, including on retry.
            logger::info("Game session journal transferred to the next tray");
            false
        } else {
            if let Err(e) = base.journal.finish() {
                logger::warn(&format!("Game recovery pending: {e}"));
            }
            true
        }
    } else {
        game_tuning::cleanup_all();
        !handoff
    };
    if flushed_exit {
        crate::features::gpu_mux::flush_deferred_power_change();
    }
    crate::reactor::notify_game_session_changed();
}

/// Returns true when a Game Mode session is currently active in-process or persisted live.
pub fn is_game_session_active() -> bool {
    if !crate::reactor::is_window_only_mode() {
        return session_lock().lock().ok().is_some_and(|s| s.exe.is_some());
    }
    read_live_status().active_exe.is_some()
}

/// Re-checks power eligibility when AC/DC transitions occur while a Game Mode session is active.
pub fn on_power_source_change() {
    if crate::reactor::is_window_only_mode() || !is_enabled() {
        return;
    }
    enqueue_coord_event(CoordEvent::PowerChanged);
}

fn handle_power_source_change_inner() {
    if !is_enabled() {
        return;
    }
    // A power change is not a foreground event. Preserve the grace timer,
    // process tuning and HUD target, including an adopted game without an HWND.
    reconcile_hardware(|journal, exe, wants_perf| {
        if !wants_perf {
            return journal.sync(None);
        }
        let rules = list_rules();
        let rule = find_matching_rule(&rules, exe).filter(|rule| rule.policy.wants_perf())?;
        let profile = resolve_rule_profile(rule, &read_config(), &list_profiles());
        journal.sync(Some((&profile, rule)))
    });
}

fn foreground_info(
    hwnd: windows::Win32::Foundation::HWND,
) -> Option<(String, String, String, u32)> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowTextW, GetWindowThreadProcessId};

    if hwnd.0.is_null() {
        return None;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        let exe = normalize_exe_name(&full)?;
        let mut tbuf = [0u16; 160];
        let tlen = GetWindowTextW(hwnd, &mut tbuf);
        let title = if tlen > 0 {
            String::from_utf16_lossy(&tbuf[..tlen as usize])
        } else {
            String::new()
        };
        Some((exe, full, title, pid))
    }
}

/// Enumerates visible top-level desktop windows (deduplicated by `.exe`) for one-click rule creation.
pub fn list_running_processes() -> Vec<RunningProcessInfo> {
    use std::collections::HashSet;
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, IsWindowVisible};

    struct Ctx {
        seen: HashSet<String>,
        items: Vec<RunningProcessInfo>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let ctx = &mut *(lparam.0 as *mut Ctx);
        if let Some((exe, path, title, pid)) = foreground_info(hwnd) {
            if !is_ignored_shell_exe(&exe)
                && !title.trim().is_empty()
                && ctx.seen.insert(exe.clone())
            {
                ctx.items.push(RunningProcessInfo {
                    exe_name: exe,
                    exe_path: path,
                    title: title.trim().chars().take(60).collect(),
                    pid,
                });
            }
        }
        BOOL(1)
    }

    let mut ctx = Ctx {
        seen: HashSet::new(),
        items: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.items.sort_by(|a, b| a.exe_name.cmp(&b.exe_name));
    ctx.items
}

fn schedule_grace_exit(secs: u32) {
    if secs == 0 {
        restore_baseline_if_active();
        return;
    }
    let grace_gen = {
        let Ok(mut s) = session_lock().lock() else {
            return;
        };
        if s.exe.is_none() {
            return;
        }
        let gen = next_grace_gen();
        s.in_grace = true;
        s.grace_gen = gen;
        persist_live_status(&s);
        gen
    };
    crate::ui::game_hud::notify_sync();
    let tid = WATCHER_TID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                tid,
                windows::Win32::UI::WindowsAndMessaging::WM_APP + 1,
                windows::Win32::Foundation::WPARAM(secs as usize),
                windows::Win32::Foundation::LPARAM(grace_gen as usize as isize),
            );
        }
    }
}

fn cancel_grace_timer() {
    let tid = WATCHER_TID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                tid,
                windows::Win32::UI::WindowsAndMessaging::WM_APP + 2,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }
}

fn schedule_fs_recheck() {
    let tid = WATCHER_TID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                tid,
                windows::Win32::UI::WindowsAndMessaging::WM_APP + 3,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }
}

fn cancel_fs_recheck() {
    let tid = WATCHER_TID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                tid,
                windows::Win32::UI::WindowsAndMessaging::WM_APP + 4,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }
}

fn schedule_throttle_maint() {
    let tid = WATCHER_TID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                tid,
                windows::Win32::UI::WindowsAndMessaging::WM_APP + 5,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }
}

fn cancel_throttle_maint() {
    let tid = WATCHER_TID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                tid,
                windows::Win32::UI::WindowsAndMessaging::WM_APP + 6,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }
}

/// Returns `true` if `pid` is still running. Protected processes returning
/// `ERROR_ACCESS_DENIED` are treated as alive so anti-cheat games do not lose their HUD.
pub fn is_process_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_ACCESS_RIGHTS,
    };

    if pid == 0 {
        return false;
    }
    const SYNCHRONIZE: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(0x0010_0000);
    unsafe {
        match OpenProcess(SYNCHRONIZE, false, pid) {
            Ok(h) => {
                let alive = WaitForSingleObject(h, 0) != WAIT_OBJECT_0;
                let _ = CloseHandle(h);
                alive
            }
            Err(e) => e.code() != ERROR_INVALID_PARAMETER.to_hresult(),
        }
    }
}

fn on_foreground_eval(hwnd: windows::Win32::Foundation::HWND, allow_arm_recheck: bool) {
    if !is_enabled() {
        return;
    }
    let Some((exe, path, title, pid)) = foreground_info(hwnd) else {
        return;
    };
    // Ignore shell popups, tray flyouts, and MagicDeck itself so focus blips never thrash profiles,
    // except if the previously tracked game process has already exited (e.g., closed straight to desktop).
    if is_ignored_shell_exe(&exe) {
        let dead_pid = session_lock()
            .lock()
            .ok()
            .and_then(|s| s.exe.as_ref().map(|_| s.pid))
            .filter(|&p| p != 0 && !is_process_alive(p));
        if dead_pid.is_some() {
            restore_baseline_if_active();
        }
        return;
    }

    let cfg = read_config();
    let rules = list_rules();
    if let Some(rule) = find_matching_rule(&rules, &exe) {
        if rule.policy == ProcessPolicy::Ignore {
            cancel_fs_recheck();
            apply_rule(rule, pid, hwnd.0 as isize, &path, &title, false);
            return;
        }
        let is_fs = is_borderless_or_fullscreen(hwnd);
        let already_unlocked = session_lock().lock().ok().is_some_and(|s| {
            s.exe.as_deref() == Some(rule.exe_name.as_str()) && s.pid == pid && s.hud_unlocked
        });
        let hud_ready = !cfg.wait_fullscreen_for_hud || is_fs || already_unlocked;

        // For HUD-only rules with wait_fullscreen_for_hud, stay dormant until fullscreen.
        if !rule.policy.wants_perf() && !hud_ready {
            if allow_arm_recheck {
                schedule_fs_recheck();
            }
            return;
        }

        // For Game / PerfOnly rules: run performance tuning & Launch OSD IMMEDIATELY on process
        // launch, while gating HUD/ETW activation until the game window enters fullscreen/borderless.
        apply_rule(rule, pid, hwnd.0 as isize, &path, &title, hud_ready);
        if rule.policy.wants_hud() && !hud_ready {
            if allow_arm_recheck {
                schedule_fs_recheck();
            }
        } else {
            cancel_fs_recheck();
        }
        return;
    }

    if cfg.auto_fullscreen_detect && !is_non_game_fullscreen_exe(&exe) {
        if is_borderless_or_fullscreen(hwnd) {
            cancel_fs_recheck();
            let highest_hz = display::read_state().info.as_ref().map(|i| i.highest_hz);
            let mut auto_rule = make_default_rule(
                exe.clone(),
                ProcessPolicy::Game,
                (!title.trim().is_empty()).then(|| title.trim().to_string()),
                highest_hz,
            );
            auto_rule.auto_added = true;
            if upsert_rule(auto_rule.clone()).is_ok() {
                logger::info(&format!(
                    "Auto-whitelisted borderless/fullscreen window: {} (pid={pid})",
                    auto_rule.exe_name
                ));
                apply_rule(&auto_rule, pid, hwnd.0 as isize, &path, &title, true);
                return;
            }
        } else if allow_arm_recheck {
            // Game windows often open briefly in windowed/splash mode before entering borderless/fullscreen.
            schedule_fs_recheck();
        }
    } else if allow_arm_recheck {
        cancel_fs_recheck();
    }

    let tracked = session_lock().lock().ok().and_then(|s| {
        s.exe.as_ref().map(|_| {
            (
                s.pid,
                s.hud_wanted,
                s.policy.is_some_and(|p| p.wants_hud()) && !s.hud_unlocked,
            )
        })
    });
    if let Some((active_pid, hud_wanted, waiting_for_fs)) = tracked {
        if cfg.keep_hud_while_running && (hud_wanted || waiting_for_fs) {
            if is_process_alive(active_pid) {
                cancel_grace_timer();
                if let Ok(mut s) = session_lock().lock() {
                    if s.in_grace {
                        s.in_grace = false;
                        s.grace_gen = next_grace_gen();
                        persist_live_status(&s);
                    }
                }
                crate::ui::game_hud::notify_sync();
            } else {
                restore_baseline_if_active();
            }
        } else {
            schedule_grace_exit(cfg.exit_grace_secs);
        }
    }
}

/// Explicit host initialization also covers a WinUI to classic tray fallback.
pub fn resume_watcher_host() {
    let _lifecycle = WATCHER_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    SHUTTING_DOWN.store(false, Ordering::SeqCst);
}

pub fn shutdown_watcher(handoff: bool) {
    let _lifecycle = WATCHER_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    SHUTTING_DOWN.store(true, Ordering::SeqCst);
    stop_watcher_locked(handoff);
}

pub fn stop_watcher() {
    let _lifecycle = WATCHER_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    stop_watcher_locked(false);
}

fn stop_watcher_locked(handoff: bool) {
    #[cfg(feature = "auto-theme-p5")]
    THEME_WATCHER_READY.store(false, Ordering::SeqCst);
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

    WATCHER_STOP.store(true, Ordering::SeqCst);
    {
        let (lock, wake) = coord_state();
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.1 = false;
        g.0.clear();
        wake.notify_all();
    }
    disarm_game_exit_watch();
    // The hook publishes its TID only after creating its message queue and
    // checks WATCHER_STOP immediately afterwards, so no startup polling is needed.
    let tid = WATCHER_TID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
    for slot in [&WATCHER_THREAD, &COORD_THREAD] {
        let handle = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            if h.join().is_err() {
                logger::error("Game Mode worker panicked while stopping");
            }
        }
    }
    WATCHER_STARTED.store(false, Ordering::SeqCst);
    WATCHER_TID.store(0, Ordering::SeqCst);
    disarm_game_exit_watch();
    end_session(handoff);
    crate::features::game_fps_etw::stop();
}

fn reevaluate_active_session(fg_hwnd: windows::Win32::Foundation::HWND) {
    let active = session_lock()
        .lock()
        .ok()
        .and_then(|s| s.exe.clone().map(|e| (e, s.pid)));
    let Some((active_exe, active_pid)) = active else {
        clear_live_status();
        crate::ui::game_hud::notify_sync();
        return;
    };
    if !is_process_alive(active_pid) {
        restore_baseline_if_active();
        return;
    }
    let rules = list_rules();
    let Some(rule) = find_matching_rule(&rules, &active_exe) else {
        restore_baseline_if_active();
        return;
    };
    if rule.policy == ProcessPolicy::Ignore {
        restore_baseline_if_active();
        return;
    }
    let cfg = read_config();
    let fg_is_game = foreground_info(fg_hwnd)
        .is_some_and(|(e, _, _, pid)| pid == active_pid && e.eq_ignore_ascii_case(&active_exe));
    let (hwnd, unlocked) = {
        let s = session_lock().lock().unwrap_or_else(|e| e.into_inner());
        (s.hwnd, s.hud_unlocked || !cfg.wait_fullscreen_for_hud)
    };
    let keep = fg_is_game
        || (cfg.keep_hud_while_running
            && rule.policy.wants_hud()
            && (cfg.hud_enabled || !unlocked));
    // A configuration change is a real reconciliation, including transitions
    // to or from a HUD-only policy (including adopted sessions with hwnd == 0).
    if hwnd != 0 || active_pid != 0 {
        apply_rule_inner(rule, active_pid, hwnd, "", "", unlocked, true);
    }
    if !keep {
        schedule_grace_exit(cfg.exit_grace_secs);
    }
    crate::ui::game_hud::notify_sync();
}

pub fn sync_watcher_if_changed() {
    if crate::reactor::is_window_only_mode() {
        return;
    }
    let cfg_digest = read_config_digest();
    let gpu_digest = read_gpu_oc_digest();
    if !cfg_digest.enabled {
        let was_running = WATCHER_STARTED.load(Ordering::SeqCst);
        let changed = {
            let mut cache = watcher_digests().lock().unwrap_or_else(|e| e.into_inner());
            let (cfg_changed, gpu_changed) =
                update_watcher_digests(&mut cache, cfg_digest, gpu_digest);
            cfg_changed || gpu_changed
        };
        if was_running {
            stop_watcher();
        }
        if was_running || changed {
            clear_live_status();
        }
        return;
    }
    start_watcher();
    let (cfg_changed, gpu_changed) = {
        let mut cache = watcher_digests().lock().unwrap_or_else(|e| e.into_inner());
        update_watcher_digests(&mut cache, cfg_digest, gpu_digest)
    };
    if cfg_changed {
        // SyncConfig also reconciles GPU OC for the active session.
        enqueue_coord_event(CoordEvent::SyncConfig);
    } else if gpu_changed {
        enqueue_coord_event(CoordEvent::ReconcileGpuOc);
    }
}

pub fn sync_watcher() {
    if crate::reactor::is_window_only_mode() {
        return;
    }
    let cfg_digest = read_config_digest();
    let gpu_digest = read_gpu_oc_digest();
    let enabled = cfg_digest.enabled;
    {
        let mut cache = watcher_digests().lock().unwrap_or_else(|e| e.into_inner());
        let _ = update_watcher_digests(&mut cache, cfg_digest, gpu_digest);
    }
    if enabled {
        start_watcher();
        // Re-evaluate the current foreground window off the tray UI thread so edits apply without Alt+Tab.
        enqueue_coord_event(CoordEvent::SyncConfig);
    } else {
        stop_watcher();
        clear_live_status();
    }
}

/// Starts the zero-polling `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` watcher thread.
pub fn start_watcher() {
    let _lifecycle = WATCHER_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    if SHUTTING_DOWN.load(Ordering::SeqCst) {
        return;
    }
    {
        let mut cache = watcher_digests().lock().unwrap_or_else(|e| e.into_inner());
        if cache.config.is_none() {
            cache.config = Some(read_config_digest());
            cache.gpu_oc = Some(read_gpu_oc_digest());
        }
    }
    if !is_enabled() || WATCHER_STARTED.load(Ordering::SeqCst) {
        return;
    }
    reconcile_recovery_journal_on_startup();
    let old = WATCHER_THREAD
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(h) = old {
        let _ = h.join();
    }
    WATCHER_STARTED.store(true, Ordering::SeqCst);
    WATCHER_STOP.store(false, Ordering::SeqCst);
    if !start_coordinator() {
        WATCHER_STARTED.store(false, Ordering::SeqCst);
        return;
    }
    let adopted = {
        let s = session_lock().lock().unwrap_or_else(|e| e.into_inner());
        s.exe.as_ref().map(|_| (s.pid, s.generation))
    };
    if let Some((pid, generation)) = adopted {
        arm_game_exit_watch(pid, generation, process_creation_time(pid));
    }
    let handle = std::thread::Builder::new()
        .name("md-app-profiles".into())
        .spawn(|| {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::System::Threading::GetCurrentThreadId;
            use windows::Win32::UI::Accessibility::{
                SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK,
            };
            use windows::Win32::UI::WindowsAndMessaging::{
                DispatchMessageW, GetForegroundWindow, GetMessageW, KillTimer, PeekMessageW,
                SetTimer, TranslateMessage, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MOVESIZEEND, MSG,
                PM_NOREMOVE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_TIMER,
            };

            const MSG_ARM_GRACE: u32 = WM_APP + 1;
            const MSG_CANCEL_GRACE: u32 = WM_APP + 2;
            const MSG_ARM_FS_RECHECK: u32 = WM_APP + 3;
            const MSG_CANCEL_FS_RECHECK: u32 = WM_APP + 4;
            const MSG_ARM_THROTTLE_MAINT: u32 = WM_APP + 5;
            const MSG_CANCEL_THROTTLE_MAINT: u32 = WM_APP + 6;

            unsafe extern "system" fn hook_proc(
                _hook: HWINEVENTHOOK,
                event: u32,
                hwnd: HWND,
                _id_object: i32,
                _id_child: i32,
                _event_thread: u32,
                _event_time: u32,
            ) {
                if event == EVENT_SYSTEM_FOREGROUND {
                    enqueue_coord_event(CoordEvent::Foreground {
                        hwnd_raw: hwnd.0 as isize,
                        allow_arm: true,
                    });
                } else if event == EVENT_SYSTEM_MOVESIZEEND && hwnd == GetForegroundWindow() {
                    enqueue_coord_event(CoordEvent::Foreground {
                        hwnd_raw: hwnd.0 as isize,
                        allow_arm: false,
                    });
                }
            }

            unsafe {
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                WATCHER_TID.store(GetCurrentThreadId(), Ordering::SeqCst);

                if WATCHER_STOP.load(Ordering::SeqCst) || !is_enabled() {
                    WATCHER_TID.store(0, Ordering::SeqCst);
                    WATCHER_STARTED.store(false, Ordering::SeqCst);
                    coord_state().1.notify_all();
                    return;
                }

                let hook = SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_FOREGROUND,
                    None,
                    Some(hook_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                );
                if hook.is_invalid() {
                    WATCHER_TID.store(0, Ordering::SeqCst);
                    WATCHER_STARTED.store(false, Ordering::SeqCst);
                    coord_state().1.notify_all();
                    return;
                }
                let move_hook = SetWinEventHook(
                    EVENT_SYSTEM_MOVESIZEEND,
                    EVENT_SYSTEM_MOVESIZEEND,
                    None,
                    Some(hook_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                );

                // Hot-evaluate whatever is currently focused when starting up (off the hook thread).
                enqueue_coord_event(CoordEvent::Foreground {
                    hwnd_raw: GetForegroundWindow().0 as isize,
                    allow_arm: true,
                });
                #[cfg(feature = "auto-theme-p5")]
                {
                    THEME_WATCHER_READY.store(true, Ordering::SeqCst);
                    crate::ui::game_hud::notify_sync();
                }

                let mut grace_timer_id: usize = 0;
                let mut grace_timer_gen: u64 = 0;
                let mut fs_timer_id: usize = 0;
                let mut fs_recheck_left: u8 = 0;
                let mut throttle_timer_id: usize = 0;
                while !WATCHER_STOP.load(Ordering::SeqCst)
                    && GetMessageW(&mut msg, None, 0, 0).as_bool()
                {
                    match msg.message {
                        MSG_ARM_GRACE => {
                            if grace_timer_id != 0 {
                                let _ = KillTimer(None, grace_timer_id);
                            }
                            grace_timer_gen = msg.lParam.0 as usize as u64;
                            let ms = (msg.wParam.0 as u32).saturating_mul(1000).max(200);
                            grace_timer_id = SetTimer(None, 0, ms, None);
                        }
                        MSG_CANCEL_GRACE => {
                            if grace_timer_id != 0 {
                                let _ = KillTimer(None, grace_timer_id);
                                grace_timer_id = 0;
                            }
                            grace_timer_gen = 0;
                        }
                        MSG_ARM_FS_RECHECK => {
                            if fs_timer_id != 0 {
                                let _ = KillTimer(None, fs_timer_id);
                            }
                            fs_recheck_left = 40;
                            fs_timer_id = SetTimer(None, 0, 1500, None);
                        }
                        MSG_CANCEL_FS_RECHECK => {
                            if fs_timer_id != 0 {
                                let _ = KillTimer(None, fs_timer_id);
                                fs_timer_id = 0;
                            }
                            fs_recheck_left = 0;
                        }
                        MSG_ARM_THROTTLE_MAINT => {
                            if throttle_timer_id == 0 {
                                throttle_timer_id = SetTimer(None, 0, 60_000, None);
                            }
                        }
                        MSG_CANCEL_THROTTLE_MAINT => {
                            if throttle_timer_id != 0 {
                                let _ = KillTimer(None, throttle_timer_id);
                                throttle_timer_id = 0;
                            }
                        }
                        WM_TIMER if grace_timer_id != 0 && msg.wParam.0 == grace_timer_id => {
                            let _ = KillTimer(None, grace_timer_id);
                            grace_timer_id = 0;
                            let gen = grace_timer_gen;
                            grace_timer_gen = 0;
                            enqueue_coord_event(CoordEvent::GraceExpired(gen));
                        }
                        WM_TIMER if fs_timer_id != 0 && msg.wParam.0 == fs_timer_id => {
                            let _ = KillTimer(None, fs_timer_id);
                            fs_timer_id = 0;
                            fs_recheck_left = fs_recheck_left.saturating_sub(1);
                            enqueue_coord_event(CoordEvent::FsRecheckTick);
                            if fs_recheck_left > 0 {
                                fs_timer_id = SetTimer(None, 0, 1500, None);
                            }
                        }
                        WM_TIMER if throttle_timer_id != 0 && msg.wParam.0 == throttle_timer_id => {
                            enqueue_coord_event(CoordEvent::ThrottleMaintenanceTick);
                        }
                        _ => {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                }
                if grace_timer_id != 0 {
                    let _ = KillTimer(None, grace_timer_id);
                }
                if fs_timer_id != 0 {
                    let _ = KillTimer(None, fs_timer_id);
                }
                if throttle_timer_id != 0 {
                    let _ = KillTimer(None, throttle_timer_id);
                }
                if !move_hook.is_invalid() {
                    let _ = UnhookWinEvent(move_hook);
                }
                let _ = UnhookWinEvent(hook);
            }
            #[cfg(feature = "auto-theme-p5")]
            THEME_WATCHER_READY.store(false, Ordering::SeqCst);
            WATCHER_TID.store(0, Ordering::SeqCst);
            WATCHER_STARTED.store(false, Ordering::SeqCst);
            coord_state().1.notify_all();
        });
    match handle {
        Ok(h) => {
            *WATCHER_THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
        }
        Err(_) => {
            WATCHER_STARTED.store(false, Ordering::SeqCst);
            coord_state().1.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_matches_app_profile_rules() {
        assert_eq!(
            normalize_exe_name(r#" "C:\Games\Cyberpunk\Cyberpunk2077.exe" "#).as_deref(),
            Some("cyberpunk2077.exe")
        );
        assert_eq!(normalize_exe_name("cs2").as_deref(), Some("cs2.exe"));
        assert_eq!(normalize_exe_name("   "), None);

        let rules = vec![AppProfileRule {
            exe_name: "cs2.exe".into(),
            policy: ProcessPolicy::Game,
            profile_id: None,
            performance_mode: Some("Hunter".into()),
            hunter_gear: Some(5),
            turbo_mode: Some("gaming".into()),
            refresh_hz: Some(165),
            color_mode: None,
            etw_enabled: true,
            display_name: None,
            auto_added: false,
        }];
        assert!(find_matching_rule(&rules, "CS2.EXE").is_some());
        assert!(find_matching_rule(&rules, "notepad.exe").is_none());

        let builtins = builtin_optimization_profiles();
        assert_eq!(builtins.len(), 3);
        let cfg = GameModeConfig::default();
        let resolved_default = resolve_rule_profile(&rules[0], &cfg, &builtins);
        assert_eq!(resolved_default.id, PRESET_PROFILE_3A);
        assert_eq!(resolved_default.effective_memory_trim_tier(), 1);
        assert!(resolved_default.high_res_timer);
        assert_eq!(resolved_default.xbox_on_demand_mode, 0);

        let mut custom_rule = rules[0].clone();
        custom_rule.profile_id = Some(PRESET_PROFILE_ESPORTS.into());
        let resolved_esports = resolve_rule_profile(&custom_rule, &cfg, &builtins);
        assert_eq!(resolved_esports.id, PRESET_PROFILE_ESPORTS);
        assert_eq!(resolved_esports.effective_memory_trim_tier(), 2);
        assert!(resolved_esports.lock_win_key);
        assert_eq!(resolved_esports.xbox_on_demand_mode, 0);

        // Legacy OptimizationProfile JSON without `xboxOnDemandMode` deserializes cleanly to 0.
        let legacy_prof: OptimizationProfile =
            serde_json::from_str(r#"{"id":"p1","name":"legacy","builtin":false}"#).unwrap();
        assert_eq!(legacy_prof.xbox_on_demand_mode, 0);
    }

    #[test]
    fn deserializes_legacy_rule_without_new_fields() {
        let json = r#"[{"exeName":"forza.exe","performanceMode":"Hunter","turboMode":"gaming","refreshHz":165,"colorMode":null}]"#;
        let rules: Vec<AppProfileRule> = serde_json::from_str(json).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].policy, ProcessPolicy::Game);
        assert_eq!(rules[0].hunter_gear, None);
        assert!(rules[0].etw_enabled);
        assert!(!rules[0].auto_added);
    }

    #[test]
    fn hud_layout_normalizes_reorders_and_migrates_vram_cleanly() {
        let mut cfg = GameModeConfig {
            show_frametime: true,
            show_clock: false,
            ..Default::default()
        };
        let init = cfg.normalized_hud_layout();
        assert_eq!(init.len(), 5);
        assert_eq!(
            init.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["fps", "cpu", "gpu", "vram", "sys"]
        );
        assert!(cfg.has_enabled_item("fps", "ft"));
        assert!(!cfg.has_enabled_item("sys", "clock"));

        cfg.move_hud_section("gpu", -1);
        let after_sec = cfg.normalized_hud_layout();
        assert_eq!(after_sec[0].id, "fps");
        assert_eq!(after_sec[1].id, "gpu");
        assert_eq!(after_sec[2].id, "cpu");
        assert_eq!(after_sec[3].id, "vram");

        cfg.move_hud_item("cpu", "freq", -2);
        let cpu = cfg
            .normalized_hud_layout()
            .into_iter()
            .find(|s| s.id == "cpu")
            .unwrap();
        assert_eq!(cpu.items[0].id, "freq");

        // Disabling `gpu` leaves `vram` independent.
        cfg.set_hud_section_enabled("gpu", false);
        assert!(!cfg.has_enabled_item("gpu", "temp"));
        assert!(!cfg.show_gpu);
        assert!(cfg.show_vram);

        cfg.set_hud_section_enabled("vram", false);
        assert!(!cfg.show_vram);

        cfg.reset_hud_layout();
        assert_eq!(cfg.normalized_hud_layout()[1].id, "cpu");
        assert!(cfg.has_enabled_item("gpu", "temp"));
        assert!(cfg.has_enabled_item("vram", "used"));

        // Legacy 4-section config (VRAM items inside `gpu`) migrates cleanly into `vram` right after `gpu`.
        let legacy = GameModeConfig {
            hud_layout: vec![
                HudSectionConfig {
                    id: "gpu".into(),
                    enabled: true,
                    items: vec![
                        HudItemConfig {
                            id: "temp".into(),
                            enabled: true,
                        },
                        HudItemConfig {
                            id: "vram_temp".into(),
                            enabled: false,
                        },
                        HudItemConfig {
                            id: "vram_freq".into(),
                            enabled: true,
                        },
                        HudItemConfig {
                            id: "vram".into(),
                            enabled: false,
                        },
                    ],
                },
                HudSectionConfig {
                    id: "sys".into(),
                    enabled: true,
                    items: vec![HudItemConfig {
                        id: "ram".into(),
                        enabled: true,
                    }],
                },
            ],
            ..Default::default()
        };
        let mig = legacy.normalized_hud_layout();
        assert_eq!(mig[0].id, "gpu");
        assert_eq!(mig[1].id, "vram");
        assert_eq!(mig[2].id, "sys");
        assert_eq!(
            mig[1]
                .items
                .iter()
                .map(|i| (i.id.as_str(), i.enabled))
                .collect::<Vec<_>>(),
            vec![("temp", false), ("freq", true), ("used", false)]
        );
    }

    #[test]
    fn filters_shell_executables_and_cycles_policy() {
        assert!(is_ignored_shell_exe("Explorer.exe"));
        assert!(is_ignored_shell_exe("magicdeck.exe"));
        assert!(!is_ignored_shell_exe("forza_gaming.de.exe"));
        assert!(is_non_game_fullscreen_exe("msedge.exe"));
        assert!(!is_non_game_fullscreen_exe(
            "forza_gaming.desktop.x64_release_final.exe"
        ));
        assert_eq!(ProcessPolicy::Game.cycle(), ProcessPolicy::HudOnly);
        assert_eq!(ProcessPolicy::HudOnly.cycle(), ProcessPolicy::PerfOnly);
        assert_eq!(ProcessPolicy::PerfOnly.cycle(), ProcessPolicy::Ignore);
        assert_eq!(ProcessPolicy::Ignore.cycle(), ProcessPolicy::Game);
    }

    #[test]
    fn config_cache_updates_on_raw_change_and_removal() {
        let mut cfg = GameModeConfig::default();
        cfg.exit_grace_secs = 99;
        cfg.hud_font_size = 24;
        let raw1 = serde_json::to_string(&cfg).unwrap();
        let parsed1 = read_config_from_raw(Some(raw1.clone()));
        assert_eq!(parsed1.exit_grace_secs, 60);
        assert_eq!(parsed1.hud_font_size, 18);

        let parsed1_cached = read_config_from_raw(Some(raw1));
        assert_eq!(parsed1_cached.exit_grace_secs, 60);
        assert_eq!(parsed1_cached.hud_font_size, 18);

        cfg.exit_grace_secs = 12;
        let raw2 = serde_json::to_string(&cfg).unwrap();
        let parsed2 = read_config_from_raw(Some(raw2));
        assert_eq!(parsed2.exit_grace_secs, 12);

        let parsed_default = read_config_from_raw(None);
        assert_eq!(parsed_default, GameModeConfig::default());
    }

    #[test]
    fn stale_exit_event_does_not_end_new_game() {
        let session = ActiveSession {
            exe: Some("b.exe".into()),
            pid: 42,
            generation: 3,
            ..Default::default()
        };
        assert!(!matches_exit(&session, 12, 2));
        assert!(!matches_exit(&session, 42, 2)); // PID reuse
        assert!(!matches_exit(&session, 12, 3));
        assert!(matches_exit(&session, 42, 3));
    }

    #[test]
    fn rules_and_profiles_cache_roundtrip_and_preserve_baseline() {
        let rules = vec![AppProfileRule {
            exe_name: "game_a.exe".into(),
            policy: ProcessPolicy::Game,
            profile_id: None,
            performance_mode: Some("Hunter".into()),
            hunter_gear: Some(5),
            turbo_mode: Some("gaming".into()),
            refresh_hz: Some(165),
            color_mode: None,
            etw_enabled: true,
            display_name: None,
            auto_added: false,
        }];
        let raw_rules = serde_json::to_string(&rules).unwrap();
        let r1 = read_rules_from_raw(Some(raw_rules.clone()));
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].exe_name, "game_a.exe");
        let r1_cached = read_rules_from_raw(Some(raw_rules));
        assert_eq!(r1_cached, r1);
        assert!(read_rules_from_raw(None).is_empty());

        let mut profs = builtin_optimization_profiles();
        profs[0].high_res_timer = false;
        let raw_profs = serde_json::to_string(&profs).unwrap();
        let p1 = read_profiles_from_raw(Some(raw_profs.clone()));
        assert!(!p1[0].high_res_timer);
        let p1_cached = read_profiles_from_raw(Some(raw_profs));
        assert_eq!(p1_cached[0].id, p1[0].id);
        let p_default = read_profiles_from_raw(None);
        assert!(p_default.len() >= 3);

        let mut base = SavedBaseline::default();
        base.runtime.timer_raised = true;
        assert!(base.has_any_runtime_applied());
        let mut switched = base.clone();
        switched.runtime.timer_raised = false;
        assert!(!switched.has_any_runtime_applied());
        assert!(base.has_any_runtime_applied());
    }

    #[test]
    fn watcher_digest_suppresses_noop_and_prefers_config_sync() {
        let mut cache = WatcherDigests::default();
        let cfg1 = ConfigDigest {
            enabled: true,
            cfg_raw: Some("a".into()),
            rules_raw: None,
            profiles_raw: None,
        };
        let gpu1 = (Some(1), Some(0), Some(100), Some(200));
        assert_eq!(
            update_watcher_digests(&mut cache, cfg1.clone(), gpu1),
            (true, true)
        );
        assert_eq!(
            update_watcher_digests(&mut cache, cfg1.clone(), gpu1),
            (false, false)
        );

        let gpu2 = (Some(1), Some(0), Some(150), Some(200));
        assert_eq!(
            update_watcher_digests(&mut cache, cfg1.clone(), gpu2),
            (false, true)
        );
        assert_eq!(
            update_watcher_digests(&mut cache, cfg1.clone(), gpu2),
            (false, false)
        );

        let mut cfg2 = cfg1;
        cfg2.rules_raw = Some("[]".into());
        assert_eq!(update_watcher_digests(&mut cache, cfg2, gpu1), (true, true));
    }
}
